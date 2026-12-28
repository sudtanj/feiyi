//! End-to-end tests: start the real daemon binary on a free port with a
//! throwaway home, then talk to it over HTTP and WebSocket exactly like the
//! app does. A fake `claude` script stands in for the Claude Code CLI.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

struct Daemon {
    child: Child,
    port: u16,
    dir: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(unix)]
        reap_opencode_children(&self.dir);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("feiyi-e2e-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A stand-in for `claude -p --input-format stream-json`: answers every user
/// message with one assistant message and a successful result.
fn fake_claude(dir: &std::path::Path, mode: &str) -> PathBuf {
    let path = dir.join(format!("fake-claude-{mode}.sh"));
    let script = r#"#!/bin/sh
n=0
while IFS= read -r line; do
  case "$line" in
    *'"type":"user"'*)
      printf '%s\n' '{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"hello from fake claude"}],"usage":{"input_tokens":3,"output_tokens":4}}}'
      n=$((n+1))
      printf '{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":3,"output_tokens":4},"total_cost_usd":0.0,"session_id":"fake-session","modelUsage":{"claude-test":{"inputTokens":%d,"outputTokens":%d,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"costUSD":%d}}}\n' $((100*n)) $((10*n)) $n
      ;;
  esac
done
"#;
    let hanging = "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"type\":\"user\"'*) sleep 600 ;;\n  esac\ndone\n";
    // One tool call (running, then its result), then text: exercises rows updated in place.
    let tool = concat!(
        "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"type\":\"user\"'*)\n",
        "      printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"Bash\",\"input\":{\"command\":\"ls\"}}]}}'\n",
        "      printf '%s\\n' '{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_1\",\"content\":\"file.txt\"}]}}'\n",
        "      printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"id\":\"m2\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}'\n",
        "      printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n",
        "      ;;\n  esac\ndone\n"
    );
    // Twenty streamed text deltas in quick succession: exercises delta batching.
    let mut stream = String::from("#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"type\":\"user\"'*)\n");
    stream.push_str("      printf '%s\\n' '{\"type\":\"stream_event\",\"event\":{\"type\":\"message_start\",\"message\":{\"id\":\"m1\"}}}'\n");
    for i in 0..20 {
        stream.push_str(&format!("      printf '%s\\n' '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"w{i} \"}}}}}}'\n"));
    }
    stream.push_str("      printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n      ;;\n  esac\ndone\n");
    // Refused by the usage limit the first time (state kept next to the script,
    // since the daemon restarts the CLI), answered normally after that.
    let limit = format!(
        concat!(
            "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"type\":\"user\"'*)\n",
            "      if [ ! -e '{marker}' ]; then\n        : > '{marker}'\n",
            "        printf '%s\\n' '{{\"type\":\"rate_limit_event\",\"rate_limit_info\":{{\"status\":\"rejected\",\"resetsAt\":1,\"rateLimitType\":\"five_hour\"}}}}'\n",
            "        printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"result\":\"Session limit reached\"}}'\n",
            "      else\n",
            "        printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"back to work\"}}]}}}}'\n",
            "        printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}}'\n",
            "      fi\n      ;;\n  esac\ndone\n"
        ),
        marker = dir.join("limit-hit").display()
    );
    // A cold resume: the process's first prompt is preceded by the empty,
    // zero-token result of a stopped-notice turn (not echoed), then answered.
    let resume = r#"#!/bin/sh
first=1
while IFS= read -r line; do
  case "$line" in
    *'"type":"user"'*)
      if [ "$first" = 1 ]; then
        first=0
        printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"","usage":{"output_tokens":0}}'
      fi
      printf '%s\n' '{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"answered after the notice"}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"answered after the notice","usage":{"output_tokens":4}}'
      ;;
  esac
done
"#;
    // First prompt answered, the second refused like a `--resume` of a vanished session, the rest answered.
    let noconv = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"user"'*)
      if [ ! -e 'MARKER_ONE' ]; then
        : > 'MARKER_ONE'
      elif [ ! -e 'MARKER_TWO' ]; then
        : > 'MARKER_TWO'
        printf '%s\n' '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"No conversation found with session ID: gone"}'
        continue
      fi
      printf '%s\n' '{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"recovered"}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
  esac
done
"#
    .replace("MARKER_ONE", &dir.join("noconv-first").display().to_string())
    .replace("MARKER_TWO", &dir.join("noconv-failed").display().to_string());
    let body = match mode {
        "noconv" => noconv,
        "resume" => resume.to_string(),
        "hang" => hanging.to_string(),
        "tool" => tool.to_string(),
        "stream" => stream,
        "limit" => limit,
        // Like "ok", and saves its arguments (one per line) for the test to check.
        "args" => format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n{}", dir.join("claude-args").display(), script.trim_start_matches("#!/bin/sh\n")),
        // Like "ok", and appends every user line it receives to `claude-stdin`.
        "stdin" => script.replace("n=$((n+1))", &format!("n=$((n+1)); printf '%s\\n' \"$line\" >> '{}'", dir.join("claude-stdin").display())),
        // Like "args", and also saves the environment it was started with.
        "env" => format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n/usr/bin/env > '{}'\n{}",
            dir.join("claude-args").display(),
            dir.join("claude-env").display(),
            script.trim_start_matches("#!/bin/sh\n")
        ),
        _ => script.to_string(),
    };
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn start(tag: &str, password: Option<&str>) -> Daemon {
    start_at(unique_dir(tag), password, "ok")
}

/// Start (or restart) the daemon on an existing directory. `hang`: the fake
/// claude accepts a prompt and never answers, to simulate a turn in flight.
fn start_at(dir: PathBuf, password: Option<&str>, mode: &str) -> Daemon {
    start_with(dir, password, mode, &[])
}

/// `start_at` plus extra daemon environment variables (they override the defaults).
fn start_with(dir: PathBuf, password: Option<&str>, mode: &str, extra_env: &[(&str, &str)]) -> Daemon {
    let claude = fake_claude(&dir, mode);
    // free_port() can hand two parallel tests the same port; a daemon that
    // lost the race exits, so retry on a fresh port rather than talk to the
    // other test's daemon.
    for _ in 0..5 {
        let port = free_port();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_feiyi"));
        cmd.args(["--listen", &format!("127.0.0.1:{port}"), "--no-relay"])
            .env("PASEO_LITE_HOME", dir.join("home"))
            .env("PASEO_CLAUDE_BIN", &claude)
            .env("PASEO_CODEX_BIN", "/nonexistent/codex")
            .env("PASEO_OPENCODE_BIN", "/nonexistent/opencode")
            .env("PASEO_DEFAULT_SYSTEM_PROMPT", "")
            .env("PASEO_RETRY_MAX", "0")
            .env("PASEO_LIMIT_POLL_SECS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(dir.join("daemon.log")).expect("open daemon.log")));
        if let Some(p) = password {
            cmd.env("PASEO_PASSWORD", p);
        }
        cmd.envs(extra_env.iter().copied());
        let mut child = cmd.spawn().expect("start feiyi");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut exited = false;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                exited = true;
                break;
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                std::thread::sleep(Duration::from_millis(100));
                if matches!(child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                return Daemon { child, port, dir };
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
            panic!("daemon did not start listening on {port}");
        }
    }
    panic!("daemon kept exiting at start (port collisions?)");
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(port: u16) -> Ws {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws")).await.expect("ws connect");
    ws
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string())).await.unwrap();
}

async fn recv(ws: &mut Ws) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), ws.next()).await.expect("timed out waiting for a frame") {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(&t).unwrap(),
            Some(Ok(_)) => continue,
            other => panic!("socket closed: {other:?}"),
        }
    }
}

/// Read frames until `pick` returns something.
async fn recv_until<T>(ws: &mut Ws, mut pick: impl FnMut(&Value) -> Option<T>) -> T {
    loop {
        let v = recv(ws).await;
        if let Some(found) = pick(&v) {
            return found;
        }
    }
}

async fn hello(ws: &mut Ws, auth: Option<&str>) -> Value {
    let mut msg = json!({ "type": "hello", "protocolVersion": 1, "clientId": "test", "clientType": "cli" });
    if let Some(p) = auth {
        msg["auth"] = json!({ "password": p });
    }
    send(ws, msg).await;
    recv(ws).await
}

fn session(msg: Value) -> Value {
    json!({ "type": "session", "message": msg })
}

#[test]
fn serves_the_web_ui() {
    let d = start("http", None);
    let mut s = TcpStream::connect(("127.0.0.1", d.port)).unwrap();
    s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
    let mut body = String::new();
    s.read_to_string(&mut body).unwrap();
    assert!(body.starts_with("HTTP/1.1 200"), "{body}");
    let lower = body.to_ascii_lowercase();
    assert!(lower.contains("<html"));
    // Pairing page only: behind the password, never framed or cached, no agent/project RPCs.
    assert!(lower.contains("x-frame-options: deny"), "{body}");
    assert!(lower.contains("cache-control: no-store"), "{body}");
    assert!(lower.contains("type=\"password\""));
    assert!(lower.contains("daemon.get_pairing_offer.request"));
    assert!(!lower.contains("fetch_agents_request"));
}

#[tokio::test]
async fn handshake_announces_features() {
    let d = start("hello", None);
    let mut ws = connect(d.port).await;
    let info = hello(&mut ws, None).await;
    let payload = &info["message"]["payload"];
    assert_eq!(payload["status"], "server_info");
    assert_eq!(payload["features"]["projectAdd"], true);
    assert_eq!(payload["features"]["providerRemoval"], true);
    assert_eq!(payload["features"]["usageSources"], true);
}

#[tokio::test]
async fn rejects_incompatible_protocol_and_bad_password() {
    let d = start("auth", Some("secret"));
    let mut ws = connect(d.port).await;
    send(&mut ws, json!({ "type": "hello", "protocolVersion": 99 })).await;
    assert_eq!(recv(&mut ws).await["type"], "hello.rejected");

    let mut ws = connect(d.port).await;
    let r = hello(&mut ws, None).await;
    assert_eq!(r["type"], "hello.rejected");
    assert_eq!(r["reason"], "password_required");

    let mut ws = connect(d.port).await;
    let r = hello(&mut ws, Some("wrong")).await;
    assert_eq!(r["reason"], "incorrect_password");

    let mut ws = connect(d.port).await;
    let r = hello(&mut ws, Some("secret")).await;
    assert_eq!(r["message"]["payload"]["status"], "server_info");
}

/// The app offers its password as a `paseo.bearer.<password>` subprotocol and
/// fails the connection (1006) when the server does not select it.
#[tokio::test]
async fn selects_the_bearer_subprotocol_the_app_offers() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let d = start("bearer", Some("secret"));
    let mut req = format!("ws://127.0.0.1:{}/ws", d.port).into_client_request().unwrap();
    req.headers_mut().insert("Sec-WebSocket-Protocol", "paseo.bearer.secret".parse().unwrap());
    let (mut ws, resp) = tokio_tungstenite::connect_async(req).await.expect("ws connect with subprotocol");
    assert_eq!(resp.headers()["sec-websocket-protocol"], "paseo.bearer.secret");
    let r = hello(&mut ws, Some("secret")).await;
    assert_eq!(r["message"]["payload"]["status"], "server_info");
}

#[tokio::test]
async fn unsupported_requests_get_an_rpc_error() {
    let d = start("rpcerr", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(&mut ws, session(json!({ "type": "voice_not_in_feiyi_request", "requestId": "r1" }))).await;
    let err = recv_until(&mut ws, |v| (v["message"]["type"] == "rpc_error").then(|| v["message"]["payload"].clone())).await;
    assert_eq!(err["requestId"], "r1");
}

#[tokio::test]
async fn session_ping_gets_a_pong() {
    let d = start("ping", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let pong = rpc(&mut ws, json!({ "type": "ping", "requestId": "p1", "clientSentAt": 42 }), "pong").await;
    assert_eq!(pong["requestId"], "p1", "{pong}");
    assert_eq!(pong["clientSentAt"], 42, "{pong}");
    assert!(pong["serverSentAt"].as_u64().unwrap() > 0, "{pong}");
}

#[tokio::test]
async fn file_subscription_pushes_updates_and_entries_duplicate() {
    let d = start("filesub", None);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("a.txt"), "one").unwrap();
    let cwd = cwd.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    let info = hello(&mut ws, None).await;
    assert_eq!(info["message"]["payload"]["features"]["fsEntryDuplicate"], true);

    let sub = rpc(&mut ws, json!({ "type": "fs.file.subscribe.request", "requestId": "s1", "cwd": cwd, "path": "a.txt", "subscriptionId": "sub1" }), "fs.file.subscribe.response").await;
    assert_eq!(sub["subscriptionId"], "sub1");
    assert_eq!(sub["initial"]["status"], "ready");
    assert_eq!(sub["initial"]["size"], 3);

    std::fs::write(cwd.clone() + "/a.txt", "changed").unwrap();
    let update = recv_until(&mut ws, |v| (v["message"]["type"] == "fs.file.update").then(|| v["message"]["payload"].clone())).await;
    assert_eq!(update["subscriptionId"], "sub1");
    assert_eq!(update["version"]["size"], 7);

    let un = rpc(&mut ws, json!({ "type": "fs.file.unsubscribe.request", "requestId": "s2", "subscriptionId": "sub1" }), "fs.file.unsubscribe.response").await;
    assert_eq!(un["subscriptionId"], "sub1");

    let dup = rpc(&mut ws, json!({ "type": "fs.entry.duplicate.request", "requestId": "d1", "cwd": cwd, "path": "a.txt" }), "fs.entry.duplicate.response").await;
    assert_eq!(dup["success"], true, "{dup}");
    assert_eq!(dup["duplicatedPath"], "a copy.txt");
    assert_eq!(std::fs::read_to_string(cwd.clone() + "/a copy.txt").unwrap(), "changed");
    let outside = rpc(&mut ws, json!({ "type": "fs.entry.duplicate.request", "requestId": "d2", "cwd": cwd, "path": "../x" }), "fs.entry.duplicate.response").await;
    assert_eq!(outside["success"], false);
    assert!(outside["duplicatedPath"].is_null());
}

#[tokio::test]
async fn daemon_config_custom_models_round_trip() {
    let d = start("config", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let patch = json!({ "providers": { "claude": { "additionalModels": [{ "id": "my-custom-model", "label": "Mine" }] } } });
    send(&mut ws, session(json!({ "type": "set_daemon_config_request", "requestId": "c1", "config": patch }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "set_daemon_config_response").then_some(())).await;

    send(&mut ws, session(json!({ "type": "list_provider_models_request", "requestId": "c2", "provider": "claude" }))).await;
    let models = recv_until(&mut ws, |v| (v["message"]["type"] == "list_provider_models_response").then(|| v["message"]["payload"]["models"].clone())).await;
    assert!(models.as_array().unwrap().iter().any(|m| m["id"] == "my-custom-model" && m["label"] == "Mine"));
    for m in models.as_array().unwrap() {
        let id = m["id"].as_str().unwrap();
        if id.contains("opus") || id.contains("sonnet") {
            assert_eq!(m["defaultThinkingOptionId"], "medium", "{id}");
        } else if id.contains("haiku") {
            assert!(m.get("defaultThinkingOptionId").is_none(), "{id}");
        }
    }

    // Persisted: a second connection sees it in get_daemon_config.
    let mut ws2 = connect(d.port).await;
    hello(&mut ws2, None).await;
    send(&mut ws2, session(json!({ "type": "get_daemon_config_request", "requestId": "c3" }))).await;
    let cfg = recv_until(&mut ws2, |v| (v["message"]["type"] == "get_daemon_config_response").then(|| v["message"]["payload"]["config"].clone())).await;
    assert_eq!(cfg["providers"]["claude"]["additionalModels"][0]["id"], "my-custom-model");
}

/// `claude.downshiftPct` in the daemon config: default 70, 0 disables, over
/// 100 is capped, garbage falls back to the default.
#[tokio::test]
async fn daemon_config_reports_the_downshift_percent() {
    for (value, want) in [(None, 70), (Some("0"), 0), (Some("150"), 100), (Some("55"), 55), (Some("lots"), 70), (Some("-5"), 70)] {
        let vars: Vec<(&str, &str)> = value.map(|v| ("PASEO_CLAUDE_DOWNSHIFT_PCT", v)).into_iter().collect();
        let d = start_with(unique_dir("downshift"), None, "ok", &vars);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        send(&mut ws, session(json!({ "type": "get_daemon_config_request", "requestId": "d1" }))).await;
        let cfg = recv_until(&mut ws, |v| (v["message"]["type"] == "get_daemon_config_response").then(|| v["message"]["payload"]["config"].clone())).await;
        assert_eq!(cfg["claude"]["downshiftPct"], want, "PASEO_CLAUDE_DOWNSHIFT_PCT={value:?}");
        // The value comes from the environment: a patch cannot store its own.
        send(&mut ws, session(json!({ "type": "set_daemon_config_request", "requestId": "d2", "config": { "claude": { "downshiftPct": 5 } } }))).await;
        recv_until(&mut ws, |v| (v["message"]["type"] == "set_daemon_config_response").then_some(())).await;
        send(&mut ws, session(json!({ "type": "get_daemon_config_request", "requestId": "d3" }))).await;
        let cfg = recv_until(&mut ws, |v| (v["message"]["type"] == "get_daemon_config_response").then(|| v["message"]["payload"]["config"].clone())).await;
        assert_eq!(cfg["claude"]["downshiftPct"], want, "a config patch must not override the environment");
    }
}

/// With no 5-hour usage known the window reads 0%, so an Opus agent starts on
/// the model it asked for, at the default threshold and with downshift off.
#[tokio::test]
async fn claude_keeps_the_requested_model_while_the_window_is_empty() {
    for extra in [None, Some("0")] {
        let vars: Vec<(&str, &str)> = extra.map(|v| ("PASEO_CLAUDE_DOWNSHIFT_PCT", v)).into_iter().collect();
        let d = start_with(unique_dir("modelkeep"), None, "args", &vars);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("w1");
        std::fs::create_dir_all(&cwd).unwrap();
        let config = json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions", "model": "opus" });
        send(&mut ws, session(json!({ "type": "create_agent_request", "requestId": "m1", "config": config, "initialPrompt": "hi" }))).await;
        recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
        let args = std::fs::read_to_string(d.dir.join("claude-args")).unwrap();
        let lines: Vec<&str> = args.lines().collect();
        let i = lines.iter().position(|l| *l == "--model").expect(&args);
        assert_eq!(lines[i + 1], "opus", "{args}");
    }
}

#[tokio::test]
async fn project_add_and_list() {
    let d = start("project", None);
    let proj = d.dir.join("myproject");
    std::fs::create_dir_all(&proj).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(&mut ws, session(json!({ "type": "project.add.request", "requestId": "p1", "cwd": proj.to_string_lossy() }))).await;
    let added = recv_until(&mut ws, |v| (v["message"]["type"] == "project.add.response").then(|| v["message"]["payload"].clone())).await;
    assert!(added["error"].is_null(), "{added}");
    send(&mut ws, session(json!({ "type": "project.list.request", "requestId": "p2" }))).await;
    let list = recv_until(&mut ws, |v| (v["message"]["type"] == "project.list.response").then(|| v["message"]["payload"]["projects"].clone())).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["projectDisplayName"], "myproject");
}

#[tokio::test]
async fn agent_turn_with_fake_claude() {
    let d = start("agent", None);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({
            "type": "create_agent_request",
            "requestId": "a1",
            "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" },
            "initialPrompt": "say hi",
        })),
    )
    .await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;

    // The turn completes, and the assistant text lands in the timeline.
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    send(&mut ws, session(json!({ "type": "fetch_agent_timeline_request", "requestId": "t1", "agentId": agent_id, "direction": "tail", "limit": 50 }))).await;
    let tl = recv_until(&mut ws, |v| (v["message"]["type"] == "fetch_agent_timeline_response").then(|| v["message"]["payload"].clone())).await;
    assert!(tl["error"].is_null(), "{tl}");
    let items: Vec<String> = tl["entries"].as_array().unwrap().iter().map(|e| e["item"]["type"].as_str().unwrap().to_string()).collect();
    assert!(items.contains(&"user_message".to_string()), "{items:?}");
    assert!(items.contains(&"assistant_message".to_string()), "{items:?}");
    let text = tl["entries"].as_array().unwrap().iter().find(|e| e["item"]["type"] == "assistant_message").unwrap()["item"]["text"].as_str().unwrap().to_string();
    assert!(text.contains("hello from fake claude"));

    // Usage: the turn's tokens and cost are booked for Claude, streamed per provider.
    send(&mut ws, session(json!({ "type": "usage.list_reports.request", "requestId": "u1" }))).await;
    let mut reports = Vec::new();
    loop {
        let v = recv_until(&mut ws, |v| {
            let t = v["message"]["type"].as_str().unwrap_or("");
            (t.starts_with("usage.list_reports.") && v["message"]["payload"]["requestId"] == "u1").then(|| v["message"].clone())
        })
        .await;
        if v["type"] == "usage.list_reports.response" {
            assert!(v["payload"]["error"].is_null(), "{v}");
            break;
        }
        reports.push(v["payload"]["report"].clone());
    }
    let claude = reports.iter().find(|r| r["id"] == "claude").expect("claude report");
    let balance = |r: &Value, id: &str| r["report"]["balances"].as_array().unwrap().iter().find(|b| b["id"] == id).unwrap()["used"].clone();
    assert_eq!(balance(claude, "tokens-today"), 110, "{claude}");
    assert_eq!(balance(claude, "cost-today").as_f64(), Some(1.0));
    assert!(claude["report"]["details"].as_array().unwrap().iter().any(|d| d["label"] == "claude-test"), "{claude}");
    let model = reports.iter().find(|r| r["id"] == "claude:claude-test").expect("per-model card");
    assert_eq!(balance(model, "tokens-all"), 110, "{model}");
    assert_eq!(balance(model, "cost-7d").as_f64(), Some(1.0));
    // An agent sees its own provider, with its own spend first.
    send(&mut ws, session(json!({ "type": "usage.list_reports.request", "requestId": "u2", "agentId": agent_id }))).await;
    let mine = recv_until(&mut ws, |v| (v["message"]["type"] == "usage.list_reports.update" && v["message"]["payload"]["requestId"] == "u2").then(|| v["message"]["payload"]["report"].clone())).await;
    assert_eq!(mine["id"], "claude");
    assert_eq!(balance(&mine, "agent-tokens"), 110);

    // Clearing attention answers with the agents' snapshots, as the app's schema requires,
    // and still broadcasts the agent_update.
    send(&mut ws, session(json!({ "type": "clear_agent_attention", "requestId": "c1", "agentId": [agent_id] }))).await;
    let mut updated = false;
    let cleared = recv_until(&mut ws, |v| {
        let m = &v["message"];
        updated |= m["type"] == "agent_update" && m["payload"]["kind"] == "upsert" && m["payload"]["agent"]["id"] == agent_id && m["payload"]["agent"]["requiresAttention"] == false;
        (m["type"] == "clear_agent_attention_response").then(|| m["payload"].clone())
    })
    .await;
    // The update rides the broadcast channel and the response the connection's own, so either can arrive first.
    if !updated {
        recv_until(&mut ws, |v| {
            let m = &v["message"];
            (m["type"] == "agent_update" && m["payload"]["kind"] == "upsert" && m["payload"]["agent"]["id"] == agent_id && m["payload"]["agent"]["requiresAttention"] == false).then_some(())
        })
        .await;
    }
    assert_eq!(cleared["requestId"], "c1", "{cleared}");
    assert_eq!(cleared["agents"].as_array().unwrap().len(), 1, "{cleared}");
    assert_eq!(cleared["agents"][0]["id"], agent_id, "{cleared}");
    assert_eq!(cleared["agents"][0]["requiresAttention"], false, "{cleared}");
    assert!(cleared["agents"][0]["attentionReason"].is_null(), "{cleared}");
    let single = rpc(&mut ws, json!({ "type": "clear_agent_attention", "requestId": "c2", "agentId": agent_id }), "clear_agent_attention_response").await;
    assert_eq!(single["agentId"], agent_id, "{single}");
    assert_eq!(single["agents"][0]["id"], agent_id, "{single}");
    let unknown = rpc(&mut ws, json!({ "type": "clear_agent_attention", "requestId": "c3", "agentId": "no-such-agent" }), "clear_agent_attention_response").await;
    assert_eq!(unknown["agents"], json!([]), "{unknown}");
    assert_eq!(unknown["requestId"], "c3", "{unknown}");

    // History lists the agent, and it can be archived.
    send(&mut ws, session(json!({ "type": "fetch_agent_history_request", "requestId": "h1" }))).await;
    let hist = recv_until(&mut ws, |v| (v["message"]["type"] == "fetch_agent_history_response").then(|| v["message"]["payload"].clone())).await;
    assert_eq!(hist["entries"].as_array().unwrap().len(), 1);
    send(&mut ws, session(json!({ "type": "archive_agent_request", "requestId": "z1", "agentId": agent_id }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_archived").then_some(())).await;
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(dir).output().expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

async fn rpc(ws: &mut Ws, msg: Value, response: &str) -> Value {
    send(ws, session(msg)).await;
    recv_until(ws, |v| (v["message"]["type"] == response).then(|| v["message"]["payload"].clone())).await
}

#[tokio::test]
async fn git_actions_commit_branch_stash_history() {
    let d = start("git", None);
    let repo = d.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let cwd = repo.to_string_lossy().to_string();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    // Commit with an explicit message, and with none (auto-generated).
    std::fs::write(repo.join("a.txt"), "two\n").unwrap();
    let r = rpc(&mut ws, json!({ "type": "checkout_commit_request", "requestId": "g1", "cwd": cwd, "message": "Change a" }), "checkout_commit_response").await;
    assert_eq!(r["success"], true, "{r}");
    std::fs::write(repo.join("b.txt"), "new\n").unwrap();
    let r = rpc(&mut ws, json!({ "type": "checkout_commit_request", "requestId": "g2", "cwd": cwd }), "checkout_commit_response").await;
    assert_eq!(r["success"], true, "{r}");
    assert!(git(&repo, &["log", "-1", "--format=%s"]).contains("b.txt"));

    // Rename the branch, then check suggestions and validation see it.
    let r = rpc(&mut ws, json!({ "type": "checkout.rename_branch.request", "requestId": "g3", "cwd": cwd, "branch": "feat/x" }), "checkout.rename_branch.response").await;
    assert_eq!(r["currentBranch"], "feat/x", "{r}");
    let r = rpc(&mut ws, json!({ "type": "branch_suggestions_request", "requestId": "g4", "cwd": cwd, "query": "feat" }), "branch_suggestions_response").await;
    assert_eq!(r["branches"], json!(["feat/x"]), "{r}");
    let r = rpc(&mut ws, json!({ "type": "validate_branch_request", "requestId": "g5", "cwd": cwd, "branchName": "feat/x" }), "validate_branch_response").await;
    assert_eq!(r["exists"], true);
    let r = rpc(&mut ws, json!({ "type": "validate_branch_request", "requestId": "g6", "cwd": cwd, "branchName": "nope" }), "validate_branch_response").await;
    assert_eq!(r["exists"], false);

    // Stash a change, list it, pop it back.
    std::fs::write(repo.join("a.txt"), "three\n").unwrap();
    let r = rpc(&mut ws, json!({ "type": "stash_save_request", "requestId": "g7", "cwd": cwd, "branch": "feat/x" }), "stash_save_response").await;
    assert_eq!(r["success"], true, "{r}");
    let r = rpc(&mut ws, json!({ "type": "stash_list_request", "requestId": "g8", "cwd": cwd }), "stash_list_response").await;
    assert_eq!(r["entries"][0]["branch"], "feat/x", "{r}");
    assert_eq!(r["entries"][0]["isPaseo"], true);
    let r = rpc(&mut ws, json!({ "type": "stash_pop_request", "requestId": "g9", "cwd": cwd, "stashIndex": 0 }), "stash_pop_response").await;
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "three\n");

    // Discard brings the file back to HEAD; untracked files are removed.
    std::fs::write(repo.join("junk.txt"), "x").unwrap();
    let r = rpc(&mut ws, json!({ "type": "checkout.discard_changes.request", "requestId": "g10", "cwd": cwd, "paths": ["a.txt", "junk.txt"] }), "checkout.discard_changes.response").await;
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "two\n");
    assert!(!repo.join("junk.txt").exists());

    // Switch back to a new main and merge feat/x into it from the branch.
    git(&repo, &["branch", "main"]);
    let r = rpc(&mut ws, json!({ "type": "checkout_switch_branch_request", "requestId": "g11", "cwd": cwd, "branch": "main" }), "checkout_switch_branch_response").await;
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(r["source"], "local");

    // History with file stats, and a single commit's file diff.
    let r = rpc(&mut ws, json!({ "type": "checkout.commits.list.request", "requestId": "g12", "cwd": cwd }), "checkout.commits.list.response").await;
    let commits = r["commits"].as_array().unwrap();
    assert!(commits.len() >= 3, "{r}");
    let change_a = commits.iter().find(|c| c["subject"] == "Change a").unwrap();
    assert_eq!(change_a["files"][0]["path"], "a.txt");
    let sha = change_a["sha"].as_str().unwrap();
    let r = rpc(&mut ws, json!({ "type": "checkout.commits.file_diff.request", "requestId": "g13", "cwd": cwd, "sha": sha, "path": "a.txt" }), "checkout.commits.file_diff.response").await;
    assert_eq!(r["file"]["path"], "a.txt", "{r}");
    assert_eq!(r["file"]["additions"], 1);

    // Not a repository -> NOT_GIT_REPO; PR status without a remote -> no_remote.
    let r = rpc(&mut ws, json!({ "type": "checkout_push_request", "requestId": "g14", "cwd": d.dir.to_string_lossy() }), "checkout_push_response").await;
    assert_eq!(r["error"]["code"], "NOT_GIT_REPO", "{r}");
    let r = rpc(&mut ws, json!({ "type": "checkout_pr_status_request", "requestId": "g15", "cwd": cwd }), "checkout_pr_status_response").await;
    assert_eq!(r["authState"], "no_remote", "{r}");
    assert!(r["status"].is_null());
}

/// A turn in flight when the daemon is killed (container replaced) resumes by
/// itself after the restart, in the same conversation.
#[tokio::test]
async fn interrupted_turn_resumes_after_hard_kill() {
    let dir = unique_dir("resume");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();

    // First life: the "model" takes the prompt and never answers.
    let mut first = start_at(dir.clone(), None, "hang");
    let mut ws = connect(first.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({ "type": "create_agent_request", "requestId": "r1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "do the thing" })),
    )
    .await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    // Wait until the agent record with its running turn is on disk, then SIGKILL (no graceful flush).
    let agents_file = dir.join("home").join("agents.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let saved = std::fs::read_to_string(&agents_file).unwrap_or_default();
        if saved.contains("\"pendingTurn\":\"do the thing\"") {
            break;
        }
        assert!(Instant::now() < deadline, "pending turn never saved: {saved}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.child.kill().unwrap();
    let _ = first.child.wait();
    std::mem::forget(first); // keep the directory: it is the "volume"

    // Second life: a working model. The daemon resumes the turn on its own.
    let second = start_at(dir, None, "ok");
    let mut ws = connect(second.port).await;
    hello(&mut ws, None).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let tl = loop {
        let tl = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "r2", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
        let has_answer = tl["entries"].as_array().unwrap().iter().any(|e| e["item"]["type"] == "assistant_message");
        if has_answer {
            break tl;
        }
        assert!(Instant::now() < deadline, "turn was not resumed: {tl}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let texts: Vec<String> = tl["entries"].as_array().unwrap().iter().filter(|e| e["item"]["type"] == "notification").map(|e| e["item"]["message"].as_str().unwrap().to_string()).collect();
    assert!(texts.iter().any(|t| t.contains("restarted")), "{texts:?}");
}

/// A turn whose "finished" notice was held for background work that died with
/// the daemon gets the notice on the next start, once.
#[tokio::test]
async fn held_finished_notice_is_sent_after_restart() {
    let dir = unique_dir("held-finish");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut first = start_at(dir.clone(), None, "ok");
    let mut ws = connect(first.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({ "type": "create_agent_request", "requestId": "r1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "say hi" })),
    )
    .await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    let agents_file = dir.join("home").join("agents.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&agents_file).unwrap_or_default().contains("\"attentionReason\":\"finished\"") {
        assert!(Instant::now() < deadline, "finished turn never saved");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.child.kill().unwrap();
    let _ = first.child.wait();
    std::mem::forget(first);

    // As if the turn had ended with a background shell running: notice held, not sent.
    let mut agents: Value = serde_json::from_slice(&std::fs::read(&agents_file).unwrap()).unwrap();
    agents[0]["finishDeferred"] = json!(true);
    agents[0]["attentionReason"] = Value::Null;
    agents[0]["attentionAt"] = Value::Null;
    std::fs::write(&agents_file, serde_json::to_vec(&agents).unwrap()).unwrap();

    let _second = start_at(dir, None, "ok");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let saved: Value = serde_json::from_slice(&std::fs::read(&agents_file).unwrap()).unwrap();
        if saved[0]["attentionReason"] == "finished" && saved[0]["finishDeferred"] == false {
            break;
        }
        assert!(Instant::now() < deadline, "held notice not sent: {saved}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Run one agent through a finished turn on a throwaway daemon, kill the
/// daemon, and return its directory and `agents.json` for the test to edit.
async fn finished_agent_dir(tag: &str) -> (PathBuf, PathBuf) {
    let dir = unique_dir(tag);
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut first = start_at(dir.clone(), None, "ok");
    let mut ws = connect(first.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({ "type": "create_agent_request", "requestId": "r1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "say hi" })),
    )
    .await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    let agents_file = dir.join("home").join("agents.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&agents_file).unwrap_or_default().contains("\"attentionReason\":\"finished\"") {
        assert!(Instant::now() < deadline, "finished turn never saved");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.child.kill().unwrap();
    let _ = first.child.wait();
    std::mem::forget(first);
    (dir, agents_file)
}

fn edit_agent(agents_file: &std::path::Path, edit: impl FnOnce(&mut Value)) {
    let mut agents: Value = serde_json::from_slice(&std::fs::read(agents_file).unwrap()).unwrap();
    edit(&mut agents[0]);
    std::fs::write(agents_file, serde_json::to_vec(&agents).unwrap()).unwrap();
}

fn saved_agent(agents_file: &std::path::Path) -> Value {
    let saved: Value = serde_json::from_slice(&std::fs::read(agents_file).unwrap()).unwrap();
    saved[0].clone()
}

/// An agent that still has a turn or follow-ups to run is not idle with lost
/// background work: the restart resumes it and sends no "finished" notice.
#[tokio::test]
async fn held_finished_notice_waits_for_pending_work_after_restart() {
    for (tag, pending_turn, pending_queue) in [("held-pt", Some("do the thing"), json!([])), ("held-pq", None, json!(["next one"]))] {
        let (dir, agents_file) = finished_agent_dir(tag).await;
        edit_agent(&agents_file, |a| {
            a["finishDeferred"] = json!(true);
            a["attentionReason"] = Value::Null;
            a["attentionAt"] = Value::Null;
            a["pendingTurn"] = pending_turn.map(|t| json!(t)).unwrap_or(Value::Null);
            a["pendingQueue"] = pending_queue.clone();
        });
        // The fake CLI hangs on the resumed prompt, so the turn stays running.
        let mut d = start_at(dir, None, "hang");
        tokio::time::sleep(Duration::from_secs(4)).await;
        let a = saved_agent(&agents_file);
        assert!(a["attentionReason"].is_null(), "{tag}: notified while work pending: {a}");
        if pending_turn.is_none() {
            // The follow-up started as a new user turn, which drops the held notice.
            assert_eq!(a["finishDeferred"], false, "{tag}: {a}");
        }
        d.child.kill().unwrap();
        let _ = d.child.wait();
    }
}

/// An `agents.json` written before the flag existed loads, keeps its saved
/// attention, and is not notified again.
#[tokio::test]
async fn agents_file_without_finish_deferred_loads() {
    let (dir, agents_file) = finished_agent_dir("held-old").await;
    edit_agent(&agents_file, |a| {
        a.as_object_mut().unwrap().remove("finishDeferred");
    });
    let before = saved_agent(&agents_file);
    assert!(before.get("finishDeferred").is_none());
    let d = start_at(dir, None, "ok");
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let listed = rpc(&mut ws, json!({ "type": "fetch_agents_request", "requestId": "f1" }), "fetch_agents_response").await;
    assert_eq!(listed["entries"].as_array().map(|e| e.len()), Some(1), "{listed}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let after = saved_agent(&agents_file);
    assert_eq!(after["attentionReason"], "finished", "{after}");
    assert_eq!(after["attentionAt"], before["attentionAt"], "no new notice for an old record: {after}");
    assert_ne!(after["finishDeferred"], true, "{after}");
}

/// The held notice goes out once: later restarts leave it alone.
#[tokio::test]
async fn held_finished_notice_is_not_repeated() {
    let (dir, agents_file) = finished_agent_dir("held-once").await;
    edit_agent(&agents_file, |a| {
        a["finishDeferred"] = json!(true);
        a["attentionReason"] = Value::Null;
        a["attentionAt"] = Value::Null;
    });
    let mut second = start_at(dir.clone(), None, "ok");
    let deadline = Instant::now() + Duration::from_secs(20);
    let sent = loop {
        let a = saved_agent(&agents_file);
        if a["attentionReason"] == "finished" && a["finishDeferred"] == false {
            break a;
        }
        assert!(Instant::now() < deadline, "held notice not sent: {a}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    second.child.kill().unwrap();
    let _ = second.child.wait();
    let _third = start_at(dir, None, "ok");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let after = saved_agent(&agents_file);
    assert_eq!(after["attentionAt"], sent["attentionAt"], "notice repeated: {after}");
    assert_eq!(after["finishDeferred"], false, "{after}");
}

/// An archived agent is not worth a push: its held notice is dropped at startup.
#[tokio::test]
async fn archived_agent_is_not_notified_of_held_finish() {
    let (dir, agents_file) = finished_agent_dir("held-arch").await;
    edit_agent(&agents_file, |a| {
        a["finishDeferred"] = json!(true);
        a["attentionReason"] = Value::Null;
        a["attentionAt"] = Value::Null;
        a["archivedAt"] = json!("2026-01-01T00:00:00.000Z");
    });
    let _d = start_at(dir, None, "ok");
    tokio::time::sleep(Duration::from_secs(5)).await;
    let a = saved_agent(&agents_file);
    assert!(a["attentionReason"].is_null(), "archived agent notified: {a}");
}

/// An unloaded timeline is read from disk off the manager task; fetching it
/// and listing its prompts must still answer with the saved rows.
#[tokio::test]
async fn cold_timeline_answers_fetch_and_list_prompts() {
    let d = start_with(unique_dir("cold"), None, "ok", &[("PASEO_TIMELINE_UNLOAD_SECS", "1")]);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({ "type": "create_agent_request", "requestId": "k1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "say hi" })),
    )
    .await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;

    // Housekeeping ticks every 2 s and unloads idle timelines older than the limit.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let tl = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "k2", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    assert!(tl["error"].is_null(), "{tl}");
    let items: Vec<&str> = tl["entries"].as_array().unwrap().iter().map(|e| e["item"]["type"].as_str().unwrap()).collect();
    assert!(items.contains(&"user_message") && items.contains(&"assistant_message"), "{items:?}");

    tokio::time::sleep(Duration::from_secs(6)).await;
    let prompts = rpc(&mut ws, json!({ "type": "agent.timeline.list_prompts.request", "requestId": "k3", "agentId": agent_id }), "agent.timeline.list_prompts.response").await;
    assert!(prompts["error"].is_null(), "{prompts}");
    let previews: Vec<&str> = prompts["prompts"].as_array().unwrap().iter().map(|p| p["preview"].as_str().unwrap()).collect();
    assert_eq!(previews, ["say hi"], "{prompts}");
}

/// Create an agent, let its first turn finish, and wait until housekeeping has
/// unloaded its timeline (PASEO_TIMELINE_UNLOAD_SECS=1, tick every 2 s).
async fn cold_agent(ws: &mut Ws, cwd: &std::path::Path) -> String {
    send(
        ws,
        session(json!({ "type": "create_agent_request", "requestId": "c1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "say hi" })),
    )
    .await;
    let agent_id = recv_until(ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    recv_until(ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    agent_id
}

/// Several cold requests for one agent, sent back to back with a ping among
/// them: each gets exactly one response, the same rows a warm fetch returns,
/// and the manager answers the ping without waiting for the disk read.
#[tokio::test]
async fn concurrent_cold_requests_each_get_one_correct_response() {
    let d = start_with(unique_dir("coldmany"), None, "ok", &[("PASEO_TIMELINE_UNLOAD_SECS", "1")]);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = cold_agent(&mut ws, &cwd).await;

    for i in 0..3 {
        send(&mut ws, session(json!({ "type": "fetch_agent_timeline_request", "requestId": format!("f{i}"), "agentId": agent_id, "direction": "tail", "limit": 50 }))).await;
        send(&mut ws, session(json!({ "type": "agent.timeline.list_prompts.request", "requestId": format!("l{i}"), "agentId": agent_id }))).await;
    }
    send(&mut ws, session(json!({ "type": "ping", "requestId": "pp", "clientSentAt": 1 }))).await;

    let mut seen: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut pong = false;
    while seen.len() < 6 || !pong {
        let v = recv(&mut ws).await;
        let m = &v["message"];
        let ty = m["type"].as_str().unwrap_or("");
        if ty == "pong" {
            assert_eq!(m["payload"]["requestId"], "pp", "{m}");
            pong = true;
        } else if ty == "fetch_agent_timeline_response" || ty == "agent.timeline.list_prompts.response" {
            let rid = m["payload"]["requestId"].as_str().unwrap().to_string();
            assert!(seen.insert(rid.clone(), m["payload"].clone()).is_none(), "duplicate response for {rid}");
        }
    }
    // A late duplicate would show up as one more response to a request already answered.
    let warm = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "w", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    let rows = |p: &Value| -> Vec<(u64, u64, String)> {
        p["entries"].as_array().unwrap().iter().map(|e| (e["seqStart"].as_u64().unwrap(), e["seqEnd"].as_u64().unwrap(), e["item"]["type"].as_str().unwrap().to_string())).collect()
    };
    let expected = rows(&warm);
    assert!(expected.len() >= 2, "{warm}");
    for i in 0..3 {
        let f = &seen[&format!("f{i}")];
        assert!(f["error"].is_null(), "{f}");
        assert_eq!(rows(f), expected, "{f}");
        assert_eq!(f["window"], warm["window"], "{f}");
        let l = &seen[&format!("l{i}")];
        assert!(l["error"].is_null(), "{l}");
        let previews: Vec<&str> = l["prompts"].as_array().unwrap().iter().map(|p| p["preview"].as_str().unwrap()).collect();
        assert_eq!(previews, ["say hi"], "{l}");
    }
    let seqs: Vec<u64> = expected.iter().map(|r| r.0).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
}

/// A turn started after a cold load appends rows with seq continuing from the
/// saved ones: nothing is overwritten and nothing collides, in memory or on disk.
#[tokio::test]
async fn new_turn_after_a_cold_load_continues_the_seq() {
    let d = start_with(unique_dir("coldseq"), None, "ok", &[("PASEO_TIMELINE_UNLOAD_SECS", "1")]);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = cold_agent(&mut ws, &cwd).await;

    let fetch = |rid: &'static str| json!({ "type": "fetch_agent_timeline_request", "requestId": rid, "agentId": agent_id, "direction": "tail", "limit": 50 });
    let before = rpc(&mut ws, fetch("s1"), "fetch_agent_timeline_response").await;
    let old: Vec<(u64, u64)> = before["entries"].as_array().unwrap().iter().map(|e| (e["seqStart"].as_u64().unwrap(), e["seqEnd"].as_u64().unwrap())).collect();
    let next_before = before["window"]["nextSeq"].as_u64().unwrap();
    assert!(!old.is_empty() && old.iter().all(|r| r.1 < next_before), "{before}");

    send(&mut ws, session(json!({ "type": "send_agent_message_request", "requestId": "m1", "agentId": agent_id, "text": "and again" }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;

    let after = rpc(&mut ws, fetch("s2"), "fetch_agent_timeline_response").await;
    let rows: Vec<(u64, u64, String)> = after["entries"].as_array().unwrap().iter().map(|e| (e["seqStart"].as_u64().unwrap(), e["seqEnd"].as_u64().unwrap(), e["item"]["type"].as_str().unwrap().to_string())).collect();
    assert_eq!(&rows[..old.len()].iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(), &old, "saved rows changed: {after}");
    let new = &rows[old.len()..];
    assert!(new.iter().any(|r| r.2 == "user_message") && new.iter().any(|r| r.2 == "assistant_message"), "{rows:?}");
    assert!(new.iter().all(|r| r.0 >= next_before), "new rows reuse old seqs: {rows:?}");
    let starts: Vec<u64> = rows.iter().map(|r| r.0).collect();
    assert!(starts.windows(2).all(|w| w[0] < w[1]), "{starts:?}");
    let prompts = rpc(&mut ws, json!({ "type": "agent.timeline.list_prompts.request", "requestId": "s3", "agentId": agent_id }), "agent.timeline.list_prompts.response").await;
    let previews: Vec<&str> = prompts["prompts"].as_array().unwrap().iter().map(|p| p["preview"].as_str().unwrap()).collect();
    assert_eq!(previews, ["say hi", "and again"], "{prompts}");
}

/// Unknown agents fail the same way whether or not the cold path is involved.
#[tokio::test]
async fn timeline_requests_for_an_unknown_agent_report_not_found() {
    let d = start("coldnone", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let tl = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "n1", "agentId": "no-such-agent", "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    assert_eq!(tl["error"], "agent not found", "{tl}");
    assert_eq!(tl["requestId"], "n1");
    assert!(tl["entries"].as_array().unwrap().is_empty(), "{tl}");
    let pr = rpc(&mut ws, json!({ "type": "agent.timeline.list_prompts.request", "requestId": "n2", "agentId": "no-such-agent" }), "agent.timeline.list_prompts.response").await;
    assert_eq!(pr["error"], "agent not found", "{pr}");
    assert!(pr["prompts"].as_array().unwrap().is_empty(), "{pr}");
}

/// The first thing to touch a cold agent is a new prompt, not a fetch: its
/// rows must still continue after the saved ones.
#[tokio::test]
async fn prompt_to_a_cold_agent_then_fetch_keeps_every_row() {
    let d = start_with(unique_dir("coldprompt"), None, "ok", &[("PASEO_TIMELINE_UNLOAD_SECS", "1")]);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = cold_agent(&mut ws, &cwd).await;
    send(&mut ws, session(json!({ "type": "send_agent_message_request", "requestId": "m1", "agentId": agent_id, "text": "second" }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    let tl = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "q1", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    let entries = tl["entries"].as_array().unwrap();
    let users: Vec<&str> = entries.iter().filter(|e| e["item"]["type"] == "user_message").map(|e| e["item"]["text"].as_str().unwrap()).collect();
    assert_eq!(users, ["say hi", "second"], "{tl}");
    let starts: Vec<u64> = entries.iter().map(|e| e["seqStart"].as_u64().unwrap()).collect();
    assert!(starts.windows(2).all(|w| w[0] < w[1]), "{starts:?}");
}

/// An app that was in the background catches up with `direction: "after"`.
/// A tool call row is created "running" and later updated in place to
/// "completed": catching up from a cursor at its start must return the update.
#[tokio::test]
async fn catch_up_returns_rows_updated_in_place() {
    let d = start_at(unique_dir("catchup"), None, "tool");
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({ "type": "create_agent_request", "requestId": "c1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "list files" })),
    )
    .await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;

    let tail = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "c2", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    let tool = tail["entries"].as_array().unwrap().iter().find(|e| e["item"]["type"] == "tool_call").cloned().expect("tool call row");
    assert_eq!(tool["item"]["status"], "completed");
    let start = tool["seqStart"].as_u64().unwrap();
    assert!(tool["seqEnd"].as_u64().unwrap() > start, "the row was updated in place: {tool}");

    // The app last saw the row when it was created (cursor = its seqStart).
    let after = rpc(
        &mut ws,
        json!({ "type": "fetch_agent_timeline_request", "requestId": "c3", "agentId": agent_id, "direction": "after", "cursor": { "epoch": tail["epoch"], "seq": start }, "limit": 50 }),
        "fetch_agent_timeline_response",
    )
    .await;
    let entries = after["entries"].as_array().unwrap();
    let updated = entries.iter().find(|e| e["item"]["type"] == "tool_call").expect("updated tool call must be returned");
    assert_eq!(updated["item"]["status"], "completed");
    assert!(entries.iter().any(|e| e["item"]["type"] == "assistant_message"));
    assert_eq!(after["hasNewer"], false);
    assert_eq!(after["endCursor"]["seq"], after["window"]["maxSeq"]);
}

fn file_frame(op: u8, request_id: &str, body: &[u8]) -> Vec<u8> {
    let mut v = vec![op, request_id.len() as u8];
    v.extend_from_slice(request_id.as_bytes());
    v.extend_from_slice(body);
    v
}

/// The app's upload protocol: file.upload.request, then binary frames
/// (begin / chunks / end); the file is then attached to a message.
#[tokio::test]
async fn upload_file_and_attach_it_with_an_image() {
    let d = start("upload", None);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let content = b"line one\nline two\n";
    send(&mut ws, session(json!({ "type": "file.upload.request", "requestId": "up1", "fileName": "../notes.txt", "mimeType": "text/plain", "size": content.len(), "modifiedAt": "2026-10-11T00:00:00Z" }))).await;
    let meta = br#"{"mime":"text/plain","size":18,"encoding":"binary","modifiedAt":"2026-10-11T00:00:00Z"}"#;
    let mut begin_body = (meta.len() as u16).to_be_bytes().to_vec();
    begin_body.extend_from_slice(meta);
    ws.send(Message::Binary(file_frame(0x10, "up1", &begin_body))).await.unwrap();
    ws.send(Message::Binary(file_frame(0x11, "up1", &content[..9]))).await.unwrap();
    ws.send(Message::Binary(file_frame(0x11, "up1", &content[9..]))).await.unwrap();
    ws.send(Message::Binary(file_frame(0x12, "up1", b""))).await.unwrap();
    let up = recv_until(&mut ws, |v| (v["message"]["type"] == "file.upload.response").then(|| v["message"]["payload"].clone())).await;
    assert!(up["error"].is_null(), "{up}");
    let file = up["file"].clone();
    assert_eq!(file["fileName"], "notes.txt", "path components are stripped");
    let saved = std::fs::read(file["path"].as_str().unwrap()).unwrap();
    assert_eq!(saved, content);

    // Create an agent and send a message with the file and an inline image.
    send(&mut ws, session(json!({ "type": "create_agent_request", "requestId": "a1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" } }))).await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    let png = "iVBORw0KGgo=";
    send(
        &mut ws,
        session(json!({ "type": "send_agent_message_request", "requestId": "m1", "agentId": agent_id, "text": "what is in these?", "images": [{ "data": png, "mimeType": "image/png" }], "attachments": [file] })),
    )
    .await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    let tl = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "t1", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    let bubble = tl["entries"].as_array().unwrap().iter().find(|e| e["item"]["type"] == "user_message").unwrap()["item"]["text"].as_str().unwrap().to_string();
    assert!(bubble.starts_with("what is in these?"), "{bubble}");
    assert!(bubble.contains("📎") && bubble.contains("notes.txt") && bubble.contains("image.png"), "{bubble}");
    assert!(!bubble.contains("Path:"), "agent notes stay out of the bubble: {bubble}");
}

#[tokio::test]
async fn streamed_text_is_sent_in_batches() {
    let d = start_at(unique_dir("stream"), None, "stream");
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({ "type": "create_agent_request", "requestId": "s1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "talk" })),
    )
    .await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    // Count the assistant text messages until the turn ends.
    let mut texts = Vec::new();
    recv_until(&mut ws, |v| {
        let ev = &v["message"]["payload"]["event"];
        if v["message"]["type"] != "agent_stream" {
            return None;
        }
        if ev["type"] == "timeline" && ev["item"]["type"] == "assistant_message" {
            texts.push(ev["item"]["text"].as_str().unwrap_or("").to_string());
        }
        (ev["type"] == "turn_completed").then_some(())
    })
    .await;
    let expected: String = (0..20).map(|i| format!("w{i} ")).collect();
    assert_eq!(texts.concat(), expected);
    assert!(texts.len() < 20, "deltas were not batched: {} messages", texts.len());
    // The stored row has the whole text, before the turn ended.
    let tail = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "s2", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    let rows: Vec<&Value> = tail["entries"].as_array().unwrap().iter().filter(|e| e["item"]["type"] == "assistant_message").collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["item"]["text"], expected);
}

#[tokio::test]
async fn usage_limit_waits_and_continues() {
    let d = start_at(unique_dir("limit"), None, "limit");
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({ "type": "create_agent_request", "requestId": "l1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "build it" })),
    )
    .await;
    // The limit is announced, then the same turn carries on and completes: never fails.
    let mut noted = false;
    recv_until(&mut ws, |v| {
        let ev = &v["message"]["payload"]["event"];
        if v["message"]["type"] != "agent_stream" {
            return None;
        }
        assert_ne!(ev["type"], "turn_failed", "{ev}");
        if ev["type"] == "timeline" && ev["item"]["type"] == "notification" {
            noted |= ev["item"]["message"].as_str().unwrap_or("").starts_with("Usage limit reached");
        }
        (ev["type"] == "turn_completed").then_some(())
    })
    .await;
    assert!(noted, "the wait was not announced");
    assert!(d.dir.join("limit-hit").exists());
}

#[tokio::test]
async fn a_cold_resume_notice_result_does_not_end_the_prompts_turn() {
    let d = start_at(unique_dir("resume"), None, "resume");
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(
        &mut ws,
        session(json!({ "type": "create_agent_request", "requestId": "r1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "continue" })),
    )
    .await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    // The empty result must not end the turn: the answer arrives before turn_completed.
    let mut seen = Vec::new();
    recv_until(&mut ws, |v| {
        let ev = &v["message"]["payload"]["event"];
        if v["message"]["type"] != "agent_stream" {
            return None;
        }
        assert_ne!(ev["type"], "turn_failed", "{ev}");
        if ev["type"] == "timeline" {
            seen.push(ev["item"].clone());
        }
        (ev["type"] == "turn_completed").then_some(())
    })
    .await;
    assert!(seen.iter().any(|i| i["type"] == "assistant_message" && i["text"].as_str().unwrap_or("").contains("answered after the notice")), "turn ended before the answer: {seen:?}");
    let tl = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "r2", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    let all = tl["entries"].as_array().unwrap().iter().map(|e| e["item"].to_string()).collect::<Vec<_>>().join("\n");
    assert!(all.contains("answered after the notice"), "{all}");
    assert!(!all.contains("Something went wrong") && !all.contains("no response"), "{all}");
}

/// Start a claude chat and wait for its first turn to finish.
async fn run_chat(ws: &mut Ws, cwd: &std::path::Path, id: &str) {
    std::fs::create_dir_all(cwd).unwrap();
    let config = json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" });
    send(ws, session(json!({ "type": "create_agent_request", "requestId": id, "config": config, "initialPrompt": "hi" }))).await;
    recv_until(ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
}

#[tokio::test]
async fn company_roles_reach_claude_with_memory_and_switch_off() {
    let dir = unique_dir("company");
    std::fs::create_dir_all(dir.join("home/roles")).unwrap();
    std::fs::write(dir.join("home/roles/engineer.md"), "- acme: tabs not spaces\n").unwrap();
    let d = start_at(dir, None, "args");
    let args_file = d.dir.join("claude-args");
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let roles = json!({ "roles": { "legal": null, "tester": { "description": "Tests things.", "prompt": "You test." } } });
    send(&mut ws, session(json!({ "type": "set_daemon_config_request", "requestId": "c1", "config": roles }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "set_daemon_config_response").then_some(())).await;

    run_chat(&mut ws, &d.dir.join("w1"), "a1").await;
    let args = std::fs::read_to_string(&args_file).unwrap();
    let lines: Vec<&str> = args.lines().collect();
    let at = lines.iter().position(|l| *l == "--agents").expect("--agents passed");
    let agents: Value = serde_json::from_str(lines[at + 1]).unwrap();
    assert!(agents["engineer"]["prompt"].as_str().unwrap().contains("- acme: tabs not spaces"), "memory injected");
    assert!(agents["tester"]["prompt"].as_str().unwrap().starts_with("You test."), "custom role added");
    assert!(agents.get("legal").is_none(), "null removes a built-in role");
    assert_eq!(agents["writer"]["model"], "haiku");
    assert_eq!(agents["engineer"]["model"], "sonnet");
    assert_eq!(agents["qa"]["model"], "sonnet");
    assert!(agents["tester"].get("model").is_none(), "custom role without a model is not forced");
    assert!(agents["qa"]["tools"].as_array().unwrap().contains(&json!("mcp__feiyi__remember")));
    assert!(args.contains("You lead a one-person company") && args.contains("tester"), "lead prompt names the team");

    send(&mut ws, session(json!({ "type": "set_daemon_config_request", "requestId": "c2", "config": { "company": false } }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "set_daemon_config_response").then_some(())).await;
    run_chat(&mut ws, &d.dir.join("w2"), "a2").await;
    let args = std::fs::read_to_string(&args_file).unwrap();
    assert!(!args.lines().any(|l| l == "--agents") && !args.contains("one-person company"), "company: false turns it off");
}

/// Run `cmd` with `input` on stdin; returns the exit code and stdout.
fn pipe(mut cmd: Command, input: &str) -> (Option<i32>, String) {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().expect("spawn");
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
}

fn hook_event(tool: &str, key: &str, value: &str) -> String {
    json!({ "hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": { (key): value } }).to_string()
}

fn guard_hook(home: &std::path::Path, input: &str) -> (Option<i32>, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_feiyi"));
    cmd.arg("guard-hook").env("HOME", home).env("PASEO_LITE_HOME", home.join(".paseo-lite")).env_remove("PASEO_SECRET_GUARD");
    pipe(cmd, input)
}

fn assert_denied(out: (Option<i32>, String), what: &str) {
    assert_eq!(out.0, Some(0), "{what}");
    let v: Value = serde_json::from_str(&out.1).unwrap_or_else(|e| panic!("{what}: not JSON ({e}): {:?}", out.1));
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny", "{what}");
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse", "{what}");
}

fn assert_allowed(out: (Option<i32>, String), what: &str) {
    assert_eq!(out, (Some(0), String::new()), "{what}");
}

#[test]
fn guard_hook_denies_secrets_and_allows_ordinary_work() {
    let home = unique_dir("guard");
    let creds = home.join(".claude/.credentials.json");
    let upload = home.join(".paseo-lite/uploads/ab12/shot.png");
    for (tool, key, value) in [
        ("Read", "file_path", "~/.claude/.credentials.json"),
        ("Read", "file_path", creds.to_str().unwrap()),
        ("Bash", "command", "printenv"),
        ("Bash", "command", "echo $(env)"),
    ] {
        assert_denied(guard_hook(&home, &hook_event(tool, key, value)), value);
    }
    for (tool, key, value) in [
        ("Bash", "command", "grep -n 'env(' src/x.rs"),
        ("Bash", "command", "set -euo pipefail; ps aux"),
        ("Read", "file_path", "/work/src/main.rs"),
        ("Read", "file_path", upload.to_str().unwrap()),
    ] {
        assert_allowed(guard_hook(&home, &hook_event(tool, key, value)), value);
    }
    // Garbage on stdin never blocks a tool call.
    assert_allowed(guard_hook(&home, "not json"), "garbage");
    let _ = std::fs::remove_dir_all(&home);
}

/// The daemon as deployed holds every secret in its environment. Claude must
/// get none of the removed ones, no PID-namespace scrub flag, and a `--settings`
/// file whose guard hook command works when run exactly as written.
#[tokio::test]
async fn claude_child_gets_no_daemon_secrets_and_a_working_guard_hook() {
    let dir = unique_dir("prodenv");
    let env = [
        ("PASEO_ZILONG_API_KEY", "dummy-zilong"),
        ("PASEO_LITE_MCP_TOKEN", "dummy-mcp"),
        ("CODEX_API_KEY", "dummy-codex"),
        ("CLAUDE_CODE_OAUTH_TOKEN", "dummy-oauth"),
        ("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1"),
    ];
    let d = start_with(dir, Some("dummy-password"), "env", &env);
    let mut ws = connect(d.port).await;
    hello(&mut ws, Some("dummy-password")).await;
    run_chat(&mut ws, &d.dir.join("w1"), "a1").await;

    let child_env = std::fs::read_to_string(d.dir.join("claude-env")).unwrap();
    let keys: Vec<&str> = child_env.lines().filter_map(|l| l.split_once('=').map(|(k, _)| k)).collect();
    assert!(child_env.lines().any(|l| l == "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=0"), "scrub must be off: it breaks Bash on Linux");
    for gone in ["PASEO_ZILONG_API_KEY", "PASEO_PASSWORD", "PASEO_LITE_MCP_TOKEN", "CODEX_API_KEY"] {
        assert!(!keys.contains(&gone), "{gone} leaked into the claude child");
    }
    for value in ["dummy-zilong", "dummy-password", "dummy-mcp", "dummy-codex"] {
        assert!(!child_env.contains(value), "{value} leaked into the claude child");
    }
    assert!(keys.contains(&"PATH") && keys.contains(&"HOME"), "{keys:?}");
    assert!(child_env.lines().any(|l| l == "CLAUDE_CODE_OAUTH_TOKEN=dummy-oauth"), "claude keeps its own token");

    let args = std::fs::read_to_string(d.dir.join("claude-args")).unwrap();
    let lines: Vec<&str> = args.lines().collect();
    let at = lines.iter().position(|l| *l == "--settings").expect("--settings passed");
    let settings: Value = serde_json::from_str(&std::fs::read_to_string(lines[at + 1]).unwrap()).unwrap();
    let command = settings["hooks"]["PreToolUse"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|h| h["hooks"].as_array().unwrap())
        .filter_map(|h| h["command"].as_str())
        .find(|c| c.contains("guard-hook"))
        .expect("guard hook wired")
        .to_string();

    // Run the wired command string through a shell, as Claude Code does.
    let home = d.dir.join("hookhome");
    std::fs::create_dir_all(&home).unwrap();
    let wired = |input: &str| {
        let mut sh = Command::new("sh");
        sh.args(["-c", &command]).env("HOME", &home).env("PASEO_LITE_HOME", home.join(".paseo-lite"));
        pipe(sh, input)
    };
    assert_denied(wired(&hook_event("Bash", "command", "printenv")), "wired hook, printenv");
    assert_allowed(wired(&hook_event("Bash", "command", "ls -la")), "wired hook, ls");
}

/// The claude child gets a heap cap sized from PASEO_AGENT_MB (appended to a
/// NODE_OPTIONS already set) and the 64k output-token default.
#[tokio::test]
async fn claude_child_gets_a_heap_cap_and_the_output_token_default() {
    let vars = [("PASEO_AGENT_MB", "200"), ("NODE_OPTIONS", "--no-warnings")];
    let d = start_with(unique_dir("heapcap"), None, "env", &vars);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    run_chat(&mut ws, &d.dir.join("w1"), "a1").await;
    let saved = std::fs::read_to_string(d.dir.join("claude-env")).unwrap();
    assert!(saved.lines().any(|l| l == "NODE_OPTIONS=--no-warnings --max-old-space-size=160"), "{saved}");
    assert!(saved.lines().any(|l| l == "CLAUDE_CODE_MAX_OUTPUT_TOKENS=64000"), "{saved}");
}

/// A resume the CLI refuses ("No conversation found") drops the saved session
/// id, and the agent still answers the next prompt.
#[tokio::test]
async fn a_vanished_session_is_dropped_and_the_agent_recovers() {
    let d = start_at(unique_dir("noconv"), None, "noconv");
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "hi").await;
    let agents_file = d.dir.join("home").join("agents.json");
    let before = wait_for_saved_agent(&agents_file, "session never saved", |a| a["sessionId"].is_string()).await;

    send(&mut ws, session(json!({ "type": "send_agent_message_request", "requestId": "m2", "agentId": agent_id, "text": "again" }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_failed").then_some(())).await;
    assert!(d.dir.join("noconv-failed").exists());
    wait_for_saved_agent(&agents_file, "stale session id kept", |a| a["sessionId"] != before["sessionId"]).await;

    send(&mut ws, session(json!({ "type": "send_agent_message_request", "requestId": "m3", "agentId": agent_id, "text": "third" }))).await;
    recv_until(&mut ws, |v| {
        let ev = &v["message"]["payload"]["event"];
        (v["message"]["type"] == "agent_stream" && ev["type"] == "timeline" && ev["item"]["text"].as_str().unwrap_or("").contains("recovered")).then_some(())
    })
    .await;
}

/// The codex app-server gets the shell exclude policy. The fake codex records
/// its arguments and exits; the daemon spawns it when a codex agent is created.
#[tokio::test]
async fn codex_gets_the_shell_environment_exclude() {
    let dir = unique_dir("codexargs");
    let codex = dir.join("fake-codex.sh");
    std::fs::write(&codex, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", dir.join("codex-args").display())).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let d = start_with(dir, None, "ok", &[("PASEO_CODEX_BIN", codex.to_str().unwrap())]);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let cwd = d.dir.join("w1");
    std::fs::create_dir_all(&cwd).unwrap();
    let config = json!({ "provider": "codex", "cwd": cwd.to_string_lossy() });
    send(&mut ws, session(json!({ "type": "create_agent_request", "requestId": "x1", "config": config, "initialPrompt": "hi" }))).await;
    let file = d.dir.join("codex-args");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !file.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let args = std::fs::read_to_string(&file).expect("codex was started");
    assert!(args.lines().any(|l| l.starts_with("shell_environment_policy.exclude=") && l.contains("PASEO_*") && l.contains("*API_KEY*")), "{args}");
}

#[tokio::test]
async fn worktree_workspace_create_list_and_guarded_archive() {
    let d = start("worktree", None);
    let repo = d.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let cwd = repo.to_string_lossy().to_string();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let r = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "w1", "source": { "kind": "worktree", "cwd": cwd, "worktreeSlug": "brave-fox" } }), "workspace.create.response").await;
    assert!(r["error"].is_null(), "{r}");
    let workspace = &r["workspace"];
    assert_eq!(workspace["workspaceKind"], "worktree");
    assert_eq!(workspace["worktreeSlug"], "brave-fox");
    assert_eq!(workspace["name"], "brave-fox");
    assert_eq!(workspace["gitRuntime"]["isPaseoOwnedWorktree"], true);
    let dir = std::path::PathBuf::from(workspace["workspaceDirectory"].as_str().unwrap());
    assert!(dir.starts_with(d.dir.join("home").join("worktrees")), "{dir:?}");
    assert_eq!(git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "brave-fox");
    let id = workspace["id"].as_str().unwrap().to_string();

    let main_root = std::fs::canonicalize(&repo).unwrap();
    let r = rpc(&mut ws, json!({ "type": "checkout_status_request", "requestId": "s1", "cwd": dir.to_string_lossy() }), "checkout_status_response").await;
    assert_eq!(r["isPaseoOwnedWorktree"], true, "{r}");
    assert_eq!(std::fs::canonicalize(r["mainRepoRoot"].as_str().unwrap()).unwrap(), main_root, "{r}");
    let r = rpc(&mut ws, json!({ "type": "checkout_status_request", "requestId": "s2", "cwd": cwd }), "checkout_status_response").await;
    assert_eq!(r["isPaseoOwnedWorktree"], false, "{r}");
    assert!(r["mainRepoRoot"].is_null(), "{r}");
    let linked = d.dir.join("linked");
    git(&repo, &["worktree", "add", "-q", "-b", "elsewhere", &linked.to_string_lossy()]);
    let r = rpc(&mut ws, json!({ "type": "checkout_status_request", "requestId": "s3", "cwd": linked.to_string_lossy() }), "checkout_status_response").await;
    assert_eq!(r["isPaseoOwnedWorktree"], false, "{r}");
    assert_eq!(std::fs::canonicalize(r["mainRepoRoot"].as_str().unwrap()).unwrap(), main_root, "{r}");
    git(&repo, &["worktree", "remove", &linked.to_string_lossy()]);

    let r = rpc(&mut ws, json!({ "type": "fetch_workspaces_request", "requestId": "w2" }), "fetch_workspaces_response").await;
    assert!(r["entries"].as_array().unwrap().iter().any(|e| e["id"] == id.as_str()), "{r}");
    let r = rpc(&mut ws, json!({ "type": "paseo_worktree_list_request", "requestId": "w3", "cwd": cwd }), "paseo_worktree_list_response").await;
    assert!(r["error"].is_null(), "{r}");
    assert_eq!(r["worktrees"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["worktrees"][0]["branchName"], "brave-fox");

    let r = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "w4", "source": { "kind": "worktree", "cwd": cwd, "branchName": "bad..name" } }), "workspace.create.response").await;
    assert!(r["workspace"].is_null() && r["error"].as_str().unwrap().contains("Invalid branch name"), "{r}");
    let r = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "w5", "source": { "kind": "worktree", "cwd": cwd, "action": "checkout", "refName": "nope" } }), "workspace.create.response").await;
    assert_eq!(r["errorCode"], "unknown_branch", "{r}");

    // Uncommitted work blocks the archive and nothing changes; once clean the directory goes, the branch stays.
    std::fs::write(dir.join("draft.txt"), "wip\n").unwrap();
    let r = rpc(&mut ws, json!({ "type": "archive_workspace_request", "requestId": "w6", "workspaceId": id }), "archive_workspace_response").await;
    assert!(r["error"].as_str().unwrap().contains("uncommitted"), "{r}");
    assert!(dir.join("draft.txt").exists());
    let r = rpc(&mut ws, json!({ "type": "paseo_worktree_archive_request", "requestId": "w7", "worktreePath": dir.to_string_lossy(), "scope": "worktree" }), "paseo_worktree_archive_response").await;
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(r["error"]["code"], "NOT_ALLOWED");

    std::fs::remove_file(dir.join("draft.txt")).unwrap();
    let r = rpc(&mut ws, json!({ "type": "paseo_worktree_archive_request", "requestId": "w8", "worktreePath": dir.to_string_lossy(), "scope": "worktree" }), "paseo_worktree_archive_response").await;
    assert_eq!(r["success"], true, "{r}");
    assert!(!dir.exists());
    assert!(git(&repo, &["branch", "--list", "brave-fox"]).contains("brave-fox"));
    let r = rpc(&mut ws, json!({ "type": "paseo_worktree_list_request", "requestId": "w9", "cwd": cwd }), "paseo_worktree_list_response").await;
    assert!(r["worktrees"].as_array().unwrap().is_empty(), "{r}");
}

/// Next frame of either kind: JSON text or a binary terminal frame.
async fn recv_frame(ws: &mut Ws) -> Message {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), ws.next()).await.expect("timed out waiting for a frame") {
            Some(Ok(m @ (Message::Text(_) | Message::Binary(_)))) => return m,
            Some(Ok(_)) => continue,
            other => panic!("socket closed: {other:?}"),
        }
    }
}

/// Collect terminal output/restore frames for `slot` until they contain `needle`.
async fn terminal_output_until(ws: &mut Ws, slot: u8, needle: &str) {
    let mut seen = Vec::new();
    loop {
        if let Message::Binary(b) = recv_frame(ws).await {
            if b.len() >= 2 && (b[0] == 0x01 || b[0] == 0x05) && b[1] == slot {
                seen.extend_from_slice(&b[2..]);
            }
        }
        if String::from_utf8_lossy(&seen).contains(needle) {
            return;
        }
    }
}

async fn terminal_payload(ws: &mut Ws, kind: &str) -> Value {
    loop {
        if let Message::Text(t) = recv_frame(ws).await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["message"]["type"] == kind {
                return v["message"]["payload"].clone();
            }
        }
    }
}

#[tokio::test]
async fn terminal_runs_a_shell_streams_output_and_reattaches() {
    let d = start_with(unique_dir("term"), None, "ok", &[("SHELL", "/bin/sh")]);
    let proj = d.dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let cwd = proj.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(&mut ws, session(json!({ "type": "project.add.request", "requestId": "p1", "cwd": cwd }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "project.add.response").then_some(())).await;

    // Outside every project: refused.
    send(&mut ws, session(json!({ "type": "create_terminal_request", "requestId": "t0", "cwd": "/" }))).await;
    let refused = terminal_payload(&mut ws, "create_terminal_response").await;
    assert!(refused["terminal"].is_null() && refused["error"].is_string(), "{refused}");

    send(&mut ws, session(json!({ "type": "create_terminal_request", "requestId": "t1", "cwd": cwd }))).await;
    let created = terminal_payload(&mut ws, "create_terminal_response").await;
    assert!(created["error"].is_null(), "{created}");
    let id = created["terminal"]["id"].as_str().unwrap().to_string();

    send(&mut ws, session(json!({ "type": "list_terminals_request", "requestId": "l1", "cwd": cwd }))).await;
    let listed = terminal_payload(&mut ws, "list_terminals_response").await;
    assert_eq!(listed["terminals"][0]["id"], id.as_str());

    send(&mut ws, session(json!({ "type": "subscribe_terminal_request", "requestId": "s1", "terminalId": id, "restore": { "mode": "visible-snapshot" } }))).await;
    let sub = terminal_payload(&mut ws, "subscribe_terminal_response").await;
    assert!(sub["error"].is_null(), "{sub}");
    let slot = sub["slot"].as_u64().unwrap() as u8;

    // The command's own echo says `20+1`; only the shell's answer says `21`.
    send(&mut ws, session(json!({ "type": "terminal_input", "terminalId": id, "message": { "type": "input", "data": "echo hi-$((20+1))\n" } }))).await;
    terminal_output_until(&mut ws, slot, "hi-21").await;

    // The terminal outlives the connection: a new one gets the scrollback back.
    drop(ws);
    let mut ws2 = connect(d.port).await;
    hello(&mut ws2, None).await;
    send(&mut ws2, session(json!({ "type": "subscribe_terminal_request", "requestId": "s2", "terminalId": id, "restore": { "mode": "visible-snapshot" } }))).await;
    let sub = terminal_payload(&mut ws2, "subscribe_terminal_response").await;
    let slot = sub["slot"].as_u64().unwrap() as u8;
    terminal_output_until(&mut ws2, slot, "hi-21").await;

    // Binary input frame: opcode 0x02, slot, bytes.
    let mut frame = vec![0x02, slot];
    frame.extend_from_slice(b"exit\n");
    ws2.send(Message::Binary(frame)).await.unwrap();
    let exit = terminal_payload(&mut ws2, "terminal_stream_exit").await;
    assert_eq!(exit["terminalId"], id.as_str());
    assert_eq!(exit["subscriptionId"], sub["subscriptionId"]);

    send(&mut ws2, session(json!({ "type": "list_terminals_request", "requestId": "l2", "cwd": cwd }))).await;
    let listed = terminal_payload(&mut ws2, "list_terminals_response").await;
    assert!(listed["terminals"].as_array().unwrap().is_empty(), "{listed}");
}

/// Poll `schedule/inspect` until the schedule has `runs` runs and none is running.
async fn schedule_settled(ws: &mut Ws, id: &str, runs: usize) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let r = rpc(ws, json!({ "type": "schedule/inspect", "requestId": "poll", "scheduleId": id }), "schedule/inspect/response").await;
        let list = r["schedule"]["runs"].as_array().expect("runs").clone();
        if list.len() >= runs && list.iter().all(|run| run["status"] != "running") {
            return r["schedule"].clone();
        }
        assert!(Instant::now() < deadline, "schedule runs did not finish: {r}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn new_agent_schedule(request_id: &str, cwd: &std::path::Path) -> Value {
    json!({
        "type": "schedule/create",
        "requestId": request_id,
        "name": "build check",
        "prompt": "say hi",
        "cadence": { "type": "every", "everyMs": 3_600_000 },
        "target": { "type": "new-agent", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" } },
    })
}

#[tokio::test]
async fn schedules_create_list_run_now_pause_update_delete() {
    let d = start("schedules", None);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let created = rpc(&mut ws, new_agent_schedule("s1", &cwd), "schedule/create/response").await;
    assert!(created["error"].is_null(), "{created}");
    let schedule = &created["schedule"];
    assert_eq!((schedule["status"].as_str(), schedule["name"].as_str(), schedule["maxRuns"].is_null()), (Some("active"), Some("build check"), true), "{created}");
    assert!(schedule.get("runs").is_none(), "{created}");
    let id = schedule["id"].as_str().unwrap().to_string();

    // An interval schedule runs on creation: a new agent answers, and its output is recorded.
    let first = schedule_settled(&mut ws, &id, 1).await;
    let run = &first["runs"][0];
    assert_eq!(run["status"], "succeeded", "{first}");
    assert!(run["output"].as_str().unwrap().contains("hello from fake claude"), "{first}");
    assert!(run["agentId"].is_string() && run["error"].is_null() && run["endedAt"].is_string(), "{first}");
    assert!(first["lastRunAt"].is_string() && first["nextRunAt"].is_string(), "{first}");

    let listed = rpc(&mut ws, json!({ "type": "schedule/list", "requestId": "s2" }), "schedule/list/response").await;
    assert_eq!(listed["schedules"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["schedules"][0]["id"], id.as_str());
    assert!(listed["schedules"][0].get("runs").is_none());

    // Run now adds a run without moving the cadence.
    let ran = rpc(&mut ws, json!({ "type": "schedule/run-once", "requestId": "s3", "scheduleId": id }), "schedule/run-once/response").await;
    assert!(ran["error"].is_null(), "{ran}");
    assert_eq!(ran["schedule"]["runs"].as_array().unwrap().len(), 2, "{ran}");
    let both = schedule_settled(&mut ws, &id, 2).await;
    assert!(both["runs"].as_array().unwrap().iter().all(|r| r["status"] == "succeeded"), "{both}");
    assert_eq!(both["nextRunAt"], first["nextRunAt"]);

    // Each run's agent is archived once it finishes.
    let live = rpc(&mut ws, json!({ "type": "fetch_agents_request", "requestId": "s4" }), "fetch_agents_response").await;
    assert!(live["entries"].as_array().unwrap().is_empty(), "{live}");
    let history = rpc(&mut ws, json!({ "type": "fetch_agent_history_request", "requestId": "s5" }), "fetch_agent_history_response").await;
    assert_eq!(history["entries"].as_array().unwrap().len(), 2, "{history}");
    assert!(history["entries"].as_array().unwrap().iter().all(|e| e["agent"]["archivedAt"].is_string()), "{history}");

    let logs = rpc(&mut ws, json!({ "type": "schedule/logs", "requestId": "s6", "scheduleId": id }), "schedule/logs/response").await;
    assert_eq!(logs["runs"].as_array().unwrap().len(), 2, "{logs}");

    let paused = rpc(&mut ws, json!({ "type": "schedule/pause", "requestId": "s7", "scheduleId": id }), "schedule/pause/response").await;
    assert_eq!((paused["schedule"]["status"].as_str(), paused["schedule"]["nextRunAt"].is_null(), paused["schedule"]["pausedAt"].is_string()), (Some("paused"), true, true), "{paused}");
    let resumed = rpc(&mut ws, json!({ "type": "schedule/resume", "requestId": "s8", "scheduleId": id }), "schedule/resume/response").await;
    assert_eq!((resumed["schedule"]["status"].as_str(), resumed["schedule"]["nextRunAt"].is_string(), resumed["schedule"]["pausedAt"].is_null()), (Some("active"), true, true), "{resumed}");

    let updated = rpc(&mut ws, json!({ "type": "schedule/update", "requestId": "s9", "scheduleId": id, "name": "renamed", "cadence": { "type": "cron", "expression": "0 9 * * 1-5" }, "maxRuns": 5 }), "schedule/update/response").await;
    assert!(updated["error"].is_null(), "{updated}");
    assert_eq!((updated["schedule"]["name"].as_str(), updated["schedule"]["maxRuns"].as_u64()), (Some("renamed"), Some(5)), "{updated}");
    assert_eq!(updated["schedule"]["cadence"], json!({ "type": "cron", "expression": "0 9 * * 1-5" }));
    assert_eq!(updated["schedule"]["runs"].as_array().unwrap().len(), 2);

    let deleted = rpc(&mut ws, json!({ "type": "schedule/delete", "requestId": "s10", "scheduleId": id }), "schedule/delete/response").await;
    assert_eq!((deleted["scheduleId"].as_str(), deleted["error"].is_null()), (Some(id.as_str()), true), "{deleted}");
    let listed = rpc(&mut ws, json!({ "type": "schedule/list", "requestId": "s11" }), "schedule/list/response").await;
    assert!(listed["schedules"].as_array().unwrap().is_empty(), "{listed}");

    send(&mut ws, session(json!({ "type": "schedule/inspect", "requestId": "s12", "scheduleId": id }))).await;
    let err = recv_until(&mut ws, |v| (v["message"]["type"] == "rpc_error").then(|| v["message"]["payload"].clone())).await;
    assert_eq!((err["requestId"].as_str(), err["code"].as_str()), (Some("s12"), Some("schedule_request_failed")), "{err}");
    assert!(err["error"].as_str().unwrap().contains("not found"), "{err}");

    send(&mut ws, session(json!({ "type": "schedule/create", "requestId": "s13", "prompt": "x", "cadence": { "type": "cron", "expression": "nope" }, "target": { "type": "agent", "agentId": "a" } }))).await;
    let err = recv_until(&mut ws, |v| (v["message"]["type"] == "rpc_error").then(|| v["message"]["payload"].clone())).await;
    assert!(err["error"].as_str().unwrap().contains("5 fields"), "{err}");
}

#[tokio::test]
async fn schedules_persist_and_a_full_daemon_records_a_skipped_run() {
    let dir = unique_dir("schedcap");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let d = start_with(dir, None, "hang", &[("PASEO_CLAUDE_MAX_LIVE", "1")]);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    // One agent occupies the only slot and never answers.
    send(&mut ws, session(json!({ "type": "create_agent_request", "requestId": "a1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy() }, "initialPrompt": "wait" }))).await;
    recv_until(&mut ws, |v| (v["message"]["payload"]["status"] == "agent_created").then_some(())).await;

    let created = rpc(&mut ws, new_agent_schedule("s1", &cwd), "schedule/create/response").await;
    let id = created["schedule"]["id"].as_str().unwrap().to_string();
    let settled = schedule_settled(&mut ws, &id, 1).await;
    let run = &settled["runs"][0];
    assert_eq!(run["status"], "failed", "{settled}");
    assert!(run["error"].as_str().unwrap().contains("at capacity"), "{settled}");
    assert!(run["agentId"].is_null(), "{settled}");
    assert_eq!(settled["status"], "active");
    assert!(settled["nextRunAt"].is_string(), "{settled}");

    // A second connection reads the same schedules, and they are on disk for a restart.
    let mut ws2 = connect(d.port).await;
    hello(&mut ws2, None).await;
    let listed = rpc(&mut ws2, json!({ "type": "schedule/list", "requestId": "s2" }), "schedule/list/response").await;
    assert_eq!(listed["schedules"][0]["id"], id.as_str());
    let saved: Value = serde_json::from_slice(&std::fs::read(d.dir.join("home").join("schedules.json")).unwrap()).unwrap();
    assert_eq!(saved[0]["id"], id.as_str());
    assert_eq!(saved[0]["runs"][0]["status"], "failed");
}

#[tokio::test]
async fn entries_duplicate_copies_a_directory_tree() {
    let d = start("dupdir", None);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(cwd.join("src/sub")).unwrap();
    std::fs::write(cwd.join("src/sub/b.txt"), "two").unwrap();
    let cwd_s = cwd.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let dup = rpc(&mut ws, json!({ "type": "fs.entry.duplicate.request", "requestId": "d1", "cwd": cwd_s, "path": "src" }), "fs.entry.duplicate.response").await;
    assert_eq!((dup["success"].as_bool(), dup["duplicatedPath"].as_str()), (Some(true), Some("src copy")), "{dup}");
    assert_eq!(std::fs::read_to_string(cwd.join("src copy/sub/b.txt")).unwrap(), "two");
    let again = rpc(&mut ws, json!({ "type": "fs.entry.duplicate.request", "requestId": "d2", "cwd": cwd_s, "path": "src" }), "fs.entry.duplicate.response").await;
    assert_eq!(again["duplicatedPath"], "src copy 2", "{again}");
    let root = rpc(&mut ws, json!({ "type": "fs.entry.duplicate.request", "requestId": "d3", "cwd": cwd_s, "path": "." }), "fs.entry.duplicate.response").await;
    assert_eq!(root["success"], false, "{root}");
}

#[tokio::test]
async fn worktree_archive_succeeds_when_its_directory_was_deleted_by_hand() {
    let d = start("wtgone", None);
    let repo = d.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let cwd = repo.to_string_lossy().to_string();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let r = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "w1", "source": { "kind": "worktree", "cwd": cwd, "worktreeSlug": "gone-fox" } }), "workspace.create.response").await;
    assert!(r["error"].is_null(), "{r}");
    let dir = std::path::PathBuf::from(r["workspace"]["workspaceDirectory"].as_str().unwrap());
    let id = r["workspace"]["id"].as_str().unwrap().to_string();
    std::fs::remove_dir_all(&dir).unwrap();

    let r = rpc(&mut ws, json!({ "type": "paseo_worktree_archive_request", "requestId": "w2", "worktreePath": dir.to_string_lossy(), "scope": "worktree" }), "paseo_worktree_archive_response").await;
    assert_eq!(r["success"], true, "{r}");
    assert!(!git(&repo, &["worktree", "list", "--porcelain"]).contains("gone-fox"), "stale worktree entry was not pruned");
    assert!(git(&repo, &["branch", "--list", "gone-fox"]).contains("gone-fox"));
    let r = rpc(&mut ws, json!({ "type": "paseo_worktree_list_request", "requestId": "w3", "cwd": cwd }), "paseo_worktree_list_response").await;
    assert!(r["worktrees"].as_array().unwrap().is_empty(), "{r}");
    let r = rpc(&mut ws, json!({ "type": "fetch_workspaces_request", "requestId": "w4" }), "fetch_workspaces_response").await;
    assert!(!r["entries"].as_array().unwrap().iter().any(|e| e["id"] == id.as_str()), "{r}");
}

#[tokio::test]
async fn worktree_checks_out_a_pull_request_head_from_origin() {
    let d = start("wtpr", None);
    let remote = d.dir.join("remote.git");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare", "-b", "main"]);
    let repo = d.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]);
    git(&repo, &["checkout", "-q", "-b", "scratch"]);
    std::fs::write(repo.join("b.txt"), "from the pr\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "pr work"]);
    git(&repo, &["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "-q", "-D", "scratch"]);
    let cwd = repo.to_string_lossy().to_string();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let request = |id: &str, number: i64, ref_name: Option<&str>| {
        let mut source = json!({ "kind": "worktree", "cwd": cwd, "action": "checkout", "checkoutSource": { "kind": "change_request", "forge": "github", "number": number } });
        if let Some(name) = ref_name {
            source["refName"] = json!(name);
        }
        json!({ "type": "workspace.create.request", "requestId": id, "source": source })
    };
    let branch_of = |r: &Value| git(std::path::Path::new(r["workspace"]["workspaceDirectory"].as_str().unwrap()), &["rev-parse", "--abbrev-ref", "HEAD"]).trim().to_string();

    let r = rpc(&mut ws, request("p1", 1, Some("feature/from-pr")), "workspace.create.response").await;
    assert!(r["error"].is_null(), "{r}");
    assert_eq!(branch_of(&r), "feature/from-pr");
    let dir = std::path::PathBuf::from(r["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "from the pr\n");

    // The head branch name is taken, so the same PR lands on a numbered branch; no refName falls back to pr-<n>.
    let r = rpc(&mut ws, request("p2", 1, Some("feature/from-pr")), "workspace.create.response").await;
    assert_eq!(branch_of(&r), "feature/from-pr-2", "{r}");
    let r = rpc(&mut ws, request("p3", 1, None), "workspace.create.response").await;
    assert_eq!(branch_of(&r), "pr-1", "{r}");

    let r = rpc(&mut ws, request("p4", 99, None), "workspace.create.response").await;
    assert!(r["workspace"].is_null() && r["error"].as_str().unwrap().contains("Cannot fetch pull request 99"), "{r}");
    let r = rpc(&mut ws, request("p5", 0, None), "workspace.create.response").await;
    assert!(r["workspace"].is_null() && r["error"].as_str().unwrap().contains("positive integer"), "{r}");
}

#[tokio::test]
async fn pull_request_checkout_rejects_bad_input_cleanly_and_archive_keeps_the_branch() {
    let d = start("wtpr2", None);
    let remote = d.dir.join("remote.git");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare", "-b", "main"]);
    let repo = d.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]);
    git(&repo, &["checkout", "-q", "-b", "taken"]);
    std::fs::write(repo.join("b.txt"), "local work\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "local work"]);
    git(&repo, &["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
    git(&repo, &["checkout", "-q", "main"]);
    let cwd = repo.to_string_lossy().to_string();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let request = |id: &str, checkout_source: Value, ref_name: Option<&str>| {
        let mut source = json!({ "kind": "worktree", "cwd": cwd, "action": "checkout", "checkoutSource": checkout_source });
        if let Some(name) = ref_name {
            source["refName"] = json!(name);
        }
        json!({ "type": "workspace.create.request", "requestId": id, "source": source })
    };
    let github = |number: Value| json!({ "kind": "change_request", "forge": "github", "number": number });
    let state = || (git(&repo, &["branch", "--format=%(refname:short)"]), git(&repo, &["worktree", "list", "--porcelain"]));
    let before = state();

    let r = rpc(&mut ws, request("f1", github(json!(99)), None), "workspace.create.response").await;
    assert!(r["workspace"].is_null() && r["error"].as_str().unwrap().contains("Cannot fetch pull request 99"), "{r}");
    assert_eq!(state(), before, "a failed fetch left a branch or worktree behind");

    for (id, number) in [("n0", json!(0)), ("n1", json!(-1)), ("n2", json!("1")), ("n3", json!(1.5))] {
        let r = rpc(&mut ws, request(id, github(number.clone()), None), "workspace.create.response").await;
        assert!(r["workspace"].is_null() && r["error"].as_str().unwrap().contains("positive integer"), "{number}: {r}");
        assert_eq!(state(), before, "{number} changed the repo");
    }
    let r = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "n5", "source": { "kind": "worktree", "cwd": cwd, "action": "checkout", "githubPrNumber": 0 } }), "workspace.create.response").await;
    assert!(r["workspace"].is_null() && r["error"].as_str().unwrap().contains("positive integer"), "{r}");

    let gitlab = json!({ "kind": "change_request", "forge": "gitlab", "number": 1 });
    let r = rpc(&mut ws, request("g1", gitlab, None), "workspace.create.response").await;
    assert!(r["workspace"].is_null() && r["error"].as_str().unwrap().contains("GitHub"), "{r}");
    assert_eq!(state(), before, "a non-github forge changed the repo");

    // A ref name git would read as an option, or that is not a valid ref, falls back to pr-<n>.
    for (id, name) in [("o1", "--upload-pack=touch pwned"), ("o2", "-x"), ("o3", "a..b")] {
        let r = rpc(&mut ws, request(id, github(json!(1)), Some(name)), "workspace.create.response").await;
        assert!(r["error"].is_null(), "{name}: {r}");
        let dir = std::path::PathBuf::from(r["workspace"]["workspaceDirectory"].as_str().unwrap());
        let branch = git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]).trim().to_string();
        assert!(branch.starts_with("pr-1"), "{name} gave {branch}");
        assert!(!repo.join("pwned").exists());
    }

    // An unrelated local branch has the name: the PR takes the next free one and `taken` does not move.
    let taken_head = git(&repo, &["rev-parse", "taken"]);
    let main_head = git(&repo, &["rev-parse", "main"]);
    let r = rpc(&mut ws, request("c1", github(json!(1)), Some("taken")), "workspace.create.response").await;
    assert!(r["error"].is_null(), "{r}");
    let dir = std::path::PathBuf::from(r["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "taken-2");
    assert_eq!(git(&repo, &["rev-parse", "taken"]), taken_head);
    assert_eq!(git(&repo, &["rev-parse", "taken-2"]), taken_head);
    assert_eq!(git(&repo, &["rev-parse", "main"]), main_head);

    let r = rpc(&mut ws, json!({ "type": "paseo_worktree_archive_request", "requestId": "a1", "worktreePath": dir.to_string_lossy(), "scope": "worktree" }), "paseo_worktree_archive_response").await;
    assert_eq!(r["success"], true, "{r}");
    assert!(!dir.exists(), "archive left the directory");
    assert!(git(&repo, &["branch", "--format=%(refname:short)"]).lines().any(|b| b == "taken-2"), "archive deleted the PR branch");
}

#[tokio::test]
async fn archiving_a_workspace_ends_its_terminals() {
    let d = start_with(unique_dir("termarch"), None, "ok", &[("SHELL", "/bin/sh")]);
    let proj = d.dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let cwd = proj.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let r = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "w1", "source": { "kind": "directory", "path": cwd } }), "workspace.create.response").await;
    assert!(r["error"].is_null(), "{r}");
    let workspace_id = r["workspace"]["id"].as_str().unwrap().to_string();

    send(&mut ws, session(json!({ "type": "create_terminal_request", "requestId": "t1", "cwd": cwd, "workspaceId": workspace_id }))).await;
    let created = terminal_payload(&mut ws, "create_terminal_response").await;
    assert!(created["error"].is_null(), "{created}");
    let id = created["terminal"]["id"].as_str().unwrap().to_string();
    send(&mut ws, session(json!({ "type": "subscribe_terminal_request", "requestId": "s1", "terminalId": id, "restore": { "mode": "visible-snapshot" } }))).await;
    let sub = terminal_payload(&mut ws, "subscribe_terminal_response").await;
    assert!(sub["error"].is_null(), "{sub}");

    send(&mut ws, session(json!({ "type": "archive_workspace_request", "requestId": "a1", "workspaceId": workspace_id }))).await;
    let exit = terminal_payload(&mut ws, "terminal_stream_exit").await;
    assert_eq!(exit["terminalId"], id.as_str());

    send(&mut ws, session(json!({ "type": "list_terminals_request", "requestId": "l1", "workspaceId": workspace_id }))).await;
    let listed = terminal_payload(&mut ws, "list_terminals_response").await;
    assert!(listed["terminals"].as_array().unwrap().is_empty(), "{listed}");

    send(&mut ws, session(json!({ "type": "create_terminal_request", "requestId": "t2", "cwd": cwd, "workspaceId": workspace_id }))).await;
    let refused = terminal_payload(&mut ws, "create_terminal_response").await;
    assert!(refused["terminal"].is_null() && refused["error"].is_string(), "{refused}");
}

#[tokio::test]
async fn schedule_create_rejects_an_interval_under_one_minute() {
    let d = start("schedmin", None);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    for (request_id, every_ms) in [("s1", 59_999u64), ("s2", 0)] {
        let mut msg = new_agent_schedule(request_id, &cwd);
        msg["cadence"]["everyMs"] = json!(every_ms);
        send(&mut ws, session(msg)).await;
        let err = recv_until(&mut ws, |v| (v["message"]["type"] == "rpc_error").then(|| v["message"]["payload"].clone())).await;
        assert_eq!(err["requestId"], request_id, "{err}");
        assert!(err["error"].as_str().unwrap().contains("everyMs must be between 1 minute"), "{err}");
    }
    let listed = rpc(&mut ws, json!({ "type": "schedule/list", "requestId": "s3" }), "schedule/list/response").await;
    assert!(listed["schedules"].as_array().unwrap().is_empty(), "{listed}");

    let ok = rpc(&mut ws, { let mut m = new_agent_schedule("s4", &cwd); m["cadence"]["everyMs"] = json!(60_000); m }, "schedule/create/response").await;
    assert!(ok["error"].is_null(), "{ok}");
}

/// A stand-in for `codex app-server`: starts a thread, saves every `turn/start`
/// request to `codex-turns` and completes the turn.
fn fake_codex(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("fake-codex.sh");
    let script = format!(
        concat!(
            "#!/bin/sh\nwhile IFS= read -r line; do\n",
            "  id=$(printf '%s' \"$line\" | sed -n 's/^{{\"id\":\\([0-9]*\\),.*/\\1/p')\n",
            "  [ -n \"$id\" ] || continue\n  case \"$line\" in\n",
            "    *'\"method\":\"thread/start\"'*) printf '{{\"id\":%s,\"result\":{{\"thread\":{{\"id\":\"fake-thread\"}}}}}}\\n' \"$id\" ;;\n",
            "    *'\"method\":\"turn/start\"'*)\n      printf '%s\\n' \"$line\" >> '{log}'\n",
            "      printf '{{\"id\":%s,\"result\":{{\"turn\":{{\"id\":\"t1\"}}}}}}\\n' \"$id\"\n",
            "      printf '%s\\n' '{{\"method\":\"turn/completed\",\"params\":{{\"threadId\":\"fake-thread\",\"turn\":{{\"id\":\"t1\",\"status\":\"completed\"}}}}}}' ;;\n",
            "    *) printf '{{\"id\":%s,\"result\":{{}}}}\\n' \"$id\" ;;\n  esac\ndone\n"
        ),
        log = dir.join("codex-turns").display()
    );
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

async fn wait_for_saved_agent(agents_file: &std::path::Path, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(saved) = std::fs::read(agents_file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map(|a| a[0].clone()).filter(|a| ready(a)) {
            return saved;
        }
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Picking the other provider's model on an idle agent restarts the chat on
/// that tool: session dropped, and the first prompt (only) carries the earlier
/// conversation.
#[tokio::test]
async fn switching_provider_starts_a_fresh_session_with_the_earlier_chat() {
    let dir = unique_dir("switch");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let codex = fake_codex(&dir);
    let d = start_with(dir.clone(), None, "ok", &[("PASEO_CODEX_BIN", codex.to_str().unwrap())]);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(&mut ws, session(json!({ "type": "create_agent_request", "requestId": "r1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "first question" }))).await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    let agents_file = dir.join("home").join("agents.json");
    wait_for_saved_agent(&agents_file, "claude session never saved", |a| a["sessionId"].is_string()).await;

    let switched = rpc(&mut ws, json!({ "type": "set_agent_model_request", "requestId": "s1", "agentId": agent_id, "modelId": "codex:gpt-test" }), "set_agent_model_response").await;
    assert_eq!(switched["accepted"], true, "{switched}");
    let saved = wait_for_saved_agent(&agents_file, "switch never saved", |a| a["provider"] == "codex").await;
    assert_eq!(saved["model"], "gpt-test", "{saved}");
    assert!(saved["sessionId"].is_null(), "{saved}");
    assert_eq!(saved["handoffPending"], true, "{saved}");

    let turns = dir.join("codex-turns");
    for (i, text) in ["second question", "third question"].into_iter().enumerate() {
        send(&mut ws, session(json!({ "type": "send_agent_message_request", "requestId": format!("m{i}"), "agentId": agent_id, "text": text }))).await;
        recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    }
    let sent: Vec<String> = std::fs::read_to_string(&turns).unwrap().lines().map(String::from).collect();
    assert_eq!(sent.len(), 2, "{sent:?}");
    for earlier in ["earlier session", "User: first question", "Assistant: hello from fake claude", "second question"] {
        assert!(sent[0].contains(earlier), "{earlier}: {}", sent[0]);
    }
    assert!(sent[1].contains("third question") && !sent[1].contains("earlier session"), "{}", sent[1]);
    let saved = saved_agent(&agents_file);
    assert_eq!(saved["handoffPending"], false, "{saved}");
}

#[tokio::test]
async fn switching_provider_is_refused_while_the_agent_runs() {
    let d = start_at(unique_dir("switchbusy"), None, "hang");
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(&mut ws, session(json!({ "type": "create_agent_request", "requestId": "r1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "work" }))).await;
    let agent_id = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    let refused = rpc(&mut ws, json!({ "type": "set_agent_model_request", "requestId": "s1", "agentId": agent_id, "modelId": "codex:gpt-test" }), "set_agent_model_response").await;
    assert_eq!(refused["accepted"], false, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("running"), "{refused}");
    let saved = wait_for_saved_agent(&d.dir.join("home").join("agents.json"), "agent never saved", |_| true).await;
    assert_eq!(saved["provider"], "claude", "{saved}");
}

async fn create_agent_with(ws: &mut Ws, config: Value, prompt: &str) -> String {
    send(ws, session(json!({ "type": "create_agent_request", "requestId": "c0", "config": config, "initialPrompt": prompt }))).await;
    let id = recv_until(ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
    })
    .await;
    recv_until(ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
    id
}

async fn set_model(ws: &mut Ws, agent_id: &str, model_id: &str) -> Value {
    rpc(ws, json!({ "type": "set_agent_model_request", "requestId": "sm", "agentId": agent_id, "modelId": model_id }), "set_agent_model_response").await
}

async fn send_and_wait(ws: &mut Ws, agent_id: &str, text: &str) {
    send(ws, session(json!({ "type": "send_agent_message_request", "requestId": "sw", "agentId": agent_id, "text": text }))).await;
    recv_until(ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;
}

/// Codex to Claude Code: the new Claude process gets the earlier chat once,
/// and the mode and thinking level map to their Claude equivalents.
#[tokio::test]
async fn switching_from_codex_to_claude_carries_the_chat_mode_and_thinking() {
    let dir = unique_dir("switch-back");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let codex = fake_codex(&dir);
    let d = start_with(dir.clone(), None, "stdin", &[("PASEO_CODEX_BIN", codex.to_str().unwrap())]);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = create_agent_with(&mut ws, json!({ "provider": "codex", "cwd": cwd.to_string_lossy(), "modeId": "full-access", "thinkingOptionId": "xhigh" }), "codex question").await;

    let switched = set_model(&mut ws, &agent_id, "claude:claude-test").await;
    assert_eq!(switched["accepted"], true, "{switched}");
    let agents_file = dir.join("home").join("agents.json");
    let saved = wait_for_saved_agent(&agents_file, "switch never saved", |a| a["provider"] == "claude").await;
    assert_eq!(saved["model"], "claude-test", "{saved}");
    assert_eq!(saved["modeId"], "bypassPermissions", "{saved}");
    assert_eq!(saved["thinkingOptionId"], "xhigh", "{saved}");
    assert!(saved["sessionId"].is_null() && saved["handoffPending"] == true, "{saved}");

    for text in ["claude one", "claude two"] {
        send_and_wait(&mut ws, &agent_id, text).await;
    }
    let sent: Vec<String> = std::fs::read_to_string(dir.join("claude-stdin")).unwrap().lines().map(String::from).collect();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].contains("User: codex question") && sent[0].contains("claude one"), "{}", sent[0]);
    assert!(sent[1].contains("claude two") && !sent[1].contains("earlier session"), "{}", sent[1]);
    let tl = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "t", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    let notes: Vec<&str> = tl["entries"].as_array().unwrap().iter().filter(|e| e["item"]["type"] == "notification").filter_map(|e| e["item"]["message"].as_str()).collect();
    assert!(notes.contains(&"Switched to Claude Code"), "{notes:?}");
}

/// Bypass maps to full access and `max` to `xhigh` on Codex, and back.
/// Switching back and forth keeps the agent usable.
#[tokio::test]
async fn switching_to_codex_maps_mode_and_thinking() {
    let dir = unique_dir("switch-reset");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let codex = fake_codex(&dir);
    let d = start_with(dir.clone(), None, "ok", &[("PASEO_CODEX_BIN", codex.to_str().unwrap())]);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions", "thinkingOptionId": "max" }), "hi").await;
    let agents_file = dir.join("home").join("agents.json");
    wait_for_saved_agent(&agents_file, "claude session never saved", |a| a["sessionId"].is_string()).await;
    assert_eq!(set_model(&mut ws, &agent_id, "codex:gpt-test").await["accepted"], true);
    let saved = wait_for_saved_agent(&agents_file, "switch never saved", |a| a["provider"] == "codex").await;
    assert!(saved["modeId"] == "full-access" && saved["thinkingOptionId"] == "xhigh", "{saved}");

    send_and_wait(&mut ws, &agent_id, "on codex").await;
    assert_eq!(set_model(&mut ws, &agent_id, "claude:claude-test").await["accepted"], true);
    let saved = wait_for_saved_agent(&agents_file, "switch back never saved", |a| a["provider"] == "claude").await;
    assert_eq!(saved["model"], "claude-test", "{saved}");
    assert!(saved["modeId"] == "bypassPermissions" && saved["thinkingOptionId"] == "xhigh", "{saved}");
    assert!(saved["sessionId"].is_null() && saved["handoffPending"] == true, "{saved}");
}

/// A thinking level the target model doesn't list is dropped on a switch
/// (Haiku has no effort levels); a model missing from the catalog keeps it
/// (see `switching_to_codex_maps_mode_and_thinking`, which ends on `claude-test`).
#[tokio::test]
async fn switching_to_a_model_without_the_thinking_level_drops_it() {
    let dir = unique_dir("switch-drop-thinking");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let codex = fake_codex(&dir);
    let d = start_with(dir.clone(), None, "ok", &[("PASEO_CODEX_BIN", codex.to_str().unwrap())]);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions", "thinkingOptionId": "max" }), "hi").await;
    let agents_file = dir.join("home").join("agents.json");
    wait_for_saved_agent(&agents_file, "claude session never saved", |a| a["sessionId"].is_string()).await;
    assert_eq!(set_model(&mut ws, &agent_id, "codex:gpt-test").await["accepted"], true);
    let saved = wait_for_saved_agent(&agents_file, "switch never saved", |a| a["provider"] == "codex").await;
    assert_eq!(saved["thinkingOptionId"], "xhigh", "{saved}");

    send_and_wait(&mut ws, &agent_id, "on codex").await;
    assert_eq!(set_model(&mut ws, &agent_id, "claude:claude-haiku-4-5").await["accepted"], true);
    let saved = wait_for_saved_agent(&agents_file, "switch back never saved", |a| a["provider"] == "claude").await;
    assert_eq!(saved["model"], "claude-haiku-4-5", "{saved}");
    assert!(saved["thinkingOptionId"].is_null(), "{saved}");
    assert_eq!(saved["modeId"], "bypassPermissions", "{saved}");
}

/// A model id with no provider prefix, or with the current provider's prefix,
/// only changes the model: session kept, no handoff, no notice. An unknown
/// prefix is part of the model id.
#[tokio::test]
async fn model_change_without_a_provider_change_keeps_the_session() {
    let d = start_at(unique_dir("switch-same"), None, "ok");
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions", "thinkingOptionId": "max" }), "hi").await;
    let agents_file = d.dir.join("home").join("agents.json");
    let before = wait_for_saved_agent(&agents_file, "session never saved", |a| a["sessionId"].is_string()).await;

    for (requested, expected) in [("claude-plain", "claude-plain"), ("claude:claude-prefixed", "claude-prefixed"), ("ollama:llama", "ollama:llama")] {
        assert_eq!(set_model(&mut ws, &agent_id, requested).await["accepted"], true);
        let saved = wait_for_saved_agent(&agents_file, "model never saved", |a| a["model"] == expected).await;
        assert_eq!(saved["provider"], "claude", "{saved}");
        assert_eq!(saved["sessionId"], before["sessionId"], "{saved}");
        assert_eq!(saved["modeId"], "bypassPermissions", "{saved}");
        assert_eq!(saved["thinkingOptionId"], "max", "{saved}");
        assert_ne!(saved["handoffPending"], true, "{saved}");
    }
    let tl = rpc(&mut ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "t", "agentId": agent_id, "direction": "tail", "limit": 50 }), "fetch_agent_timeline_response").await;
    assert!(!tl["entries"].as_array().unwrap().iter().any(|e| e["item"]["type"] == "notification"), "{tl}");
}

/// The handoff flag is on disk: a daemon killed right after the switch still
/// sends the earlier chat with the first prompt after it comes back.
#[tokio::test]
async fn handoff_survives_a_daemon_restart() {
    let dir = unique_dir("switch-restart");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let codex = fake_codex(&dir);
    let daemon_vars = [("PASEO_CODEX_BIN", codex.to_str().unwrap())];
    let mut first = start_with(dir.clone(), None, "ok", &daemon_vars);
    let mut ws = connect(first.port).await;
    hello(&mut ws, None).await;
    let agent_id = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "before the restart").await;
    let agents_file = dir.join("home").join("agents.json");
    wait_for_saved_agent(&agents_file, "claude session never saved", |a| a["sessionId"].is_string()).await;
    assert_eq!(set_model(&mut ws, &agent_id, "codex:gpt-test").await["accepted"], true);
    wait_for_saved_agent(&agents_file, "switch never saved", |a| a["provider"] == "codex" && a["handoffPending"] == true).await;
    first.child.kill().unwrap();
    let _ = first.child.wait();
    std::mem::forget(first);

    let second = start_with(dir.clone(), None, "ok", &daemon_vars);
    let mut ws = connect(second.port).await;
    hello(&mut ws, None).await;
    send_and_wait(&mut ws, &agent_id, "after the restart").await;
    let sent = std::fs::read_to_string(dir.join("codex-turns")).unwrap();
    assert_eq!(sent.lines().count(), 1, "{sent}");
    for earlier in ["earlier session", "User: before the restart", "Assistant: hello from fake claude", "after the restart"] {
        assert!(sent.contains(earlier), "{earlier}: {sent}");
    }
    assert_eq!(saved_agent(&agents_file)["handoffPending"], false);
}

#[tokio::test]
async fn switching_an_unknown_agent_is_refused() {
    let d = start("switch-unknown", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let r = set_model(&mut ws, "no-such-agent", "codex:gpt-test").await;
    assert_eq!(r["accepted"], false, "{r}");
}

/// A slash command is not wrapped in the handoff (it would stop being a
/// command): the earlier chat waits for the first ordinary message.
#[tokio::test]
async fn slash_command_after_a_switch_keeps_the_handoff_for_the_next_message() {
    let dir = unique_dir("switch-slash");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let codex = fake_codex(&dir);
    let d = start_with(dir.clone(), None, "ok", &[("PASEO_CODEX_BIN", codex.to_str().unwrap())]);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "first question").await;
    assert_eq!(set_model(&mut ws, &agent_id, "codex:gpt-test").await["accepted"], true);
    send_and_wait(&mut ws, &agent_id, "/init").await;
    send_and_wait(&mut ws, &agent_id, "real question").await;
    let sent: Vec<String> = std::fs::read_to_string(dir.join("codex-turns")).unwrap().lines().map(String::from).collect();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].contains("\"text\":\"/init\"") && !sent[0].contains("earlier session"), "{}", sent[0]);
    assert!(sent[1].contains("User: first question") && sent[1].contains("real question"), "{}", sent[1]);
}

async fn daemon_config(d: &Daemon) -> Value {
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    send(&mut ws, session(json!({ "type": "get_daemon_config_request", "requestId": "b1" }))).await;
    recv_until(&mut ws, |v| (v["message"]["type"] == "get_daemon_config_response").then(|| v["message"]["payload"]["config"].clone())).await
}

#[tokio::test]
async fn daemon_config_reports_backup_off_without_any_secret_fields() {
    let off = [("FEIYI_BACKUP_TURSO_URL", ""), ("FEIYI_BACKUP_TURSO_TOKEN", ""), ("FEIYI_BACKUP_PASSPHRASE", "")];
    let d = start_with(unique_dir("backup-off"), None, "ok", &off);
    let cfg = daemon_config(&d).await;
    assert_eq!(cfg["backupStatus"]["enabled"], false);
    assert!(cfg["backupStatus"]["lastError"].is_null() && cfg["backupStatus"]["lastAttemptAt"].is_null());
    assert_eq!(cfg["backupStatus"]["rowsPushed"], 0);
    assert!(cfg.get("backup").is_none());
    let text = cfg["backupStatus"].to_string();
    for word in ["url", "Url", "oken", "assphrase", "turso"] {
        assert!(!text.contains(word), "{word} in {text}");
    }
}

#[tokio::test]
async fn daemon_config_reports_backup_on_with_the_interval_and_no_secrets() {
    let on = [("FEIYI_BACKUP_TURSO_URL", "libsql://backup.invalid"), ("FEIYI_BACKUP_TURSO_TOKEN", "tok-9f3a"), ("FEIYI_BACKUP_PASSPHRASE", "pw-7c1d"), ("FEIYI_BACKUP_INTERVAL_SECS", "120")];
    let d = start_with(unique_dir("backup-on"), None, "ok", &on);
    let cfg = daemon_config(&d).await;
    assert_eq!(cfg["backupStatus"]["enabled"], true);
    assert_eq!(cfg["backupStatus"]["intervalSecs"], 120);
    let text = cfg.to_string();
    for secret in ["tok-9f3a", "pw-7c1d", "backup.invalid", "libsql"] {
        assert!(!text.contains(secret), "{secret} in the config");
    }
}

#[tokio::test]
async fn repeated_directory_workspace_create_returns_the_same_workspace() {
    let d = start("wsdup", None);
    let dir = d.dir.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = dir.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let first = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "d1", "source": { "kind": "directory", "path": cwd } }), "workspace.create.response").await;
    assert!(first["error"].is_null(), "{first}");
    let second = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "d2", "source": { "kind": "directory", "path": cwd } }), "workspace.create.response").await;
    assert_eq!(second["workspace"]["id"], first["workspace"]["id"], "{second}");

    let list = rpc(&mut ws, json!({ "type": "fetch_workspaces_request", "requestId": "l1" }), "fetch_workspaces_response").await;
    let n = list["entries"].as_array().map(|e| e.len()).unwrap_or(0);
    assert_eq!(n, 1, "{list}");
}

async fn create_dir_workspace(ws: &mut Ws, request_id: &str, path: &str) -> Value {
    rpc(ws, json!({ "type": "workspace.create.request", "requestId": request_id, "source": { "kind": "directory", "path": path } }), "workspace.create.response").await
}

#[tokio::test]
async fn directory_workspace_create_is_per_directory_and_normalizes_the_path() {
    let d = start("wsdirs", None);
    let a = d.dir.join("a");
    let b = d.dir.join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let a1 = create_dir_workspace(&mut ws, "a1", &a.to_string_lossy()).await;
    let b1 = create_dir_workspace(&mut ws, "b1", &b.to_string_lossy()).await;
    assert!(a1["error"].is_null() && b1["error"].is_null(), "{a1} {b1}");
    assert_ne!(a1["workspace"]["id"], b1["workspace"]["id"]);

    // normalize_dir canonicalizes, so these spellings all name the same directory.
    let slash = create_dir_workspace(&mut ws, "a2", &format!("{}/", a.to_string_lossy())).await;
    assert_eq!(slash["workspace"]["id"], a1["workspace"]["id"], "trailing slash: {slash}");
    let dotted = create_dir_workspace(&mut ws, "a3", &format!("{}/../a/.", a.to_string_lossy())).await;
    assert_eq!(dotted["workspace"]["id"], a1["workspace"]["id"], "dot segments: {dotted}");
    let spaced = create_dir_workspace(&mut ws, "a4", &format!("  {}  ", a.to_string_lossy())).await;
    assert_eq!(spaced["workspace"]["id"], a1["workspace"]["id"], "padded: {spaced}");

    let list = rpc(&mut ws, json!({ "type": "fetch_workspaces_request", "requestId": "l1" }), "fetch_workspaces_response").await;
    assert_eq!(list["entries"].as_array().unwrap().len(), 2, "{list}");
}

#[tokio::test]
async fn directory_workspace_create_after_archive_makes_a_new_workspace() {
    let d = start("wsarch", None);
    let dir = d.dir.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = dir.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let first = create_dir_workspace(&mut ws, "c1", &cwd).await;
    let id = first["workspace"]["id"].clone();
    let r = rpc(&mut ws, json!({ "type": "archive_workspace_request", "requestId": "c2", "workspaceId": id }), "archive_workspace_response").await;
    assert!(r["error"].is_null(), "{r}");

    let again = create_dir_workspace(&mut ws, "c3", &cwd).await;
    assert!(again["error"].is_null(), "{again}");
    assert_ne!(again["workspace"]["id"], id, "an archived workspace must not be handed back: {again}");
    assert!(again["workspace"]["archivedAt"].is_null(), "{again}");
    let repeat = create_dir_workspace(&mut ws, "c4", &cwd).await;
    assert_eq!(repeat["workspace"]["id"], again["workspace"]["id"], "{repeat}");
}

#[tokio::test]
async fn directory_workspace_create_for_a_missing_directory_still_fails() {
    let d = start("wsmissing", None);
    let gone = d.dir.join("nope").to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let r = create_dir_workspace(&mut ws, "m1", &gone).await;
    assert_eq!(r["errorCode"], "directory_not_found", "{r}");
    assert!(r["workspace"].is_null(), "{r}");
}

#[tokio::test]
async fn worktree_creates_stay_distinct_and_are_not_deduplicated() {
    let d = start("wtdup", None);
    let repo = d.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let cwd = repo.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    let root = create_dir_workspace(&mut ws, "r1", &cwd).await;
    let w1 = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "t1", "source": { "kind": "worktree", "cwd": cwd, "worktreeSlug": "one-fox" } }), "workspace.create.response").await;
    let w2 = rpc(&mut ws, json!({ "type": "workspace.create.request", "requestId": "t2", "source": { "kind": "worktree", "cwd": cwd, "worktreeSlug": "two-fox" } }), "workspace.create.response").await;
    assert!(w1["error"].is_null() && w2["error"].is_null(), "{w1} {w2}");
    let ids = [&root["workspace"]["id"], &w1["workspace"]["id"], &w2["workspace"]["id"]];
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2], "{ids:?}");
    assert_eq!(w1["workspace"]["workspaceKind"], "worktree");
    assert_eq!(w2["workspace"]["worktreeSlug"], "two-fox");
}

/// Simulates a double tap / reconnect retry: both requests are on the wire before either reply is read.
#[tokio::test]
async fn rapid_double_directory_create_yields_one_workspace() {
    let d = start("wsrapid", None);
    let dir = d.dir.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = dir.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;

    for rid in ["x1", "x2", "x3"] {
        send(&mut ws, session(json!({ "type": "workspace.create.request", "requestId": rid, "source": { "kind": "directory", "path": cwd } }))).await;
    }
    let mut ids = Vec::new();
    while ids.len() < 3 {
        let r = recv_until(&mut ws, |v| (v["message"]["type"] == "workspace.create.response").then(|| v["message"]["payload"].clone())).await;
        assert!(r["error"].is_null(), "{r}");
        ids.push(r["workspace"]["id"].clone());
    }
    assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");

    // A second socket (the reconnected client) asking again sees the same one.
    let mut ws2 = connect(d.port).await;
    hello(&mut ws2, None).await;
    let again = create_dir_workspace(&mut ws2, "x4", &cwd).await;
    assert_eq!(again["workspace"]["id"], ids[0], "{again}");
    let list = rpc(&mut ws2, json!({ "type": "fetch_workspaces_request", "requestId": "l1" }), "fetch_workspaces_response").await;
    assert_eq!(list["entries"].as_array().unwrap().len(), 1, "{list}");
}

/// One JSON-RPC call to the daemon's own MCP server, with the token from the
/// `--mcp-config` file the daemon wrote for its agents.
fn mcp_call(d: &Daemon, method: &str, params: Value) -> Value {
    let config: Value = serde_json::from_slice(&std::fs::read(d.dir.join("home").join("claude-mcp.json")).unwrap()).unwrap();
    let auth = config["mcpServers"]["feiyi"]["headers"]["Authorization"].as_str().unwrap().to_string();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
    let mut s = TcpStream::connect(("127.0.0.1", d.port)).unwrap();
    write!(s, "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, reply) = raw.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no body: {raw}"));
    assert!(head.starts_with("HTTP/1.1 200"), "{raw}");
    serde_json::from_str(reply).unwrap_or_else(|e| panic!("{e}: {reply}"))
}

#[test]
fn graph_tools_are_listed_and_say_what_to_configure_without_turso() {
    let d = start("graph", None);
    let listed = mcp_call(&d, "tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    for name in ["graph_query", "graph_impact", "graph_path", "graph_report", "graph_rebuild"] {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("{name} not listed"));
        assert_eq!(tool["annotations"]["readOnlyHint"], name != "graph_rebuild", "{name}");
    }
    let called = mcp_call(&d, "tools/call", json!({ "name": "graph_query", "arguments": { "dir": d.dir.to_str().unwrap(), "q": "main" } }));
    assert_eq!(called["result"]["isError"], true, "{called}");
    assert_eq!(called["result"]["content"][0]["text"], "code graph is off: set backup.codeGraph=true with backup.tursoUrl and backup.tursoToken");
}

/// A daemon home whose `daemon-config.json` has a backup section: the graph is
/// on unless `code_graph` is false. The host never resolves, so nothing leaves.
fn start_with_graph_config(tag: &str, code_graph: Option<bool>) -> Daemon {
    let dir = unique_dir(tag);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let mut backup = json!({ "tursoUrl": "libsql://graph.invalid", "tursoToken": "tok-graph" });
    if let Some(on) = code_graph {
        backup["codeGraph"] = json!(on);
    }
    std::fs::write(dir.join("home").join("daemon-config.json"), json!({ "backup": backup }).to_string()).unwrap();
    start_at(dir, None, "ok")
}

fn graph_status(d: &Daemon) -> Value {
    let status = mcp_call(d, "tools/call", json!({ "name": "daemon_status", "arguments": {} }));
    let text = status["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{status}"));
    serde_json::from_str::<Value>(text).unwrap()["graph"].clone()
}

#[test]
fn every_graph_tool_errors_cleanly_when_the_flag_is_off_and_status_says_so() {
    let d = start_with_graph_config("graph-off", Some(false));
    let listed = mcp_call(&d, "tools/list", json!({}));
    let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    for name in ["graph_query", "graph_impact", "graph_path", "graph_report", "graph_rebuild"] {
        assert!(names.contains(&name), "{name} not listed");
        let args = json!({ "dir": d.dir.to_str().unwrap(), "q": "main", "symbol": "main", "from": "a", "to": "b" });
        let called = mcp_call(&d, "tools/call", json!({ "name": name, "arguments": args }));
        assert_eq!(called["result"]["isError"], true, "{name}: {called}");
        let text = called["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("code graph"), "{name}: {text}");
        assert!(!text.contains("graph.invalid") && !text.contains("tok-graph"), "{name} leaks the database: {text}");
    }
    let graph = graph_status(&d);
    assert_eq!(graph["enabled"], false, "{graph}");
    assert_eq!(graph["projects"], json!([]), "{graph}");
    assert_eq!(graph["rows"], 0, "{graph}");
    assert_eq!((graph["cap"].as_u64(), graph["maxProjects"].as_u64()), (Some(400_000), Some(12)), "{graph}");
}

#[tokio::test]
async fn archiving_a_workspace_with_the_graph_off_does_not_block() {
    let d = start_with_graph_config("graph-off-archive", Some(false));
    let dir = d.dir.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = dir.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let first = create_dir_workspace(&mut ws, "g1", &cwd).await;
    let started = Instant::now();
    let r = rpc(&mut ws, json!({ "type": "archive_workspace_request", "requestId": "g2", "workspaceId": first["workspace"]["id"] }), "archive_workspace_response").await;
    assert!(r["error"].is_null(), "{r}");
    assert!(started.elapsed() < Duration::from_secs(5), "archive took {:?}", started.elapsed());
    let list = rpc(&mut ws, json!({ "type": "fetch_workspaces_request", "requestId": "g3" }), "fetch_workspaces_response").await;
    assert!(list["entries"].as_array().unwrap().is_empty(), "{list}");
}

#[tokio::test]
async fn archiving_the_last_workspace_with_an_unreachable_graph_database_still_succeeds() {
    let d = start_with_graph_config("graph-on-archive", None);
    assert_eq!(graph_status(&d)["enabled"], true, "codeGraph defaults to on");
    let dir = d.dir.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = dir.to_string_lossy().into_owned();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let first = create_dir_workspace(&mut ws, "h1", &cwd).await;
    let r = rpc(&mut ws, json!({ "type": "archive_workspace_request", "requestId": "h2", "workspaceId": first["workspace"]["id"] }), "archive_workspace_response").await;
    assert!(r["error"].is_null(), "the forget runs in the background and its failure is not the caller's: {r}");
    let called = mcp_call(&d, "tools/call", json!({ "name": "graph_report", "arguments": { "dir": cwd } }));
    assert_eq!(called["result"]["isError"], true, "{called}");
    let text = called["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("code graph database:") && !text.contains("graph.invalid") && !text.contains("tok-graph"), "{text}");
}

/// `feiyi graph-hook` with `input` on stdin and `home` as the daemon home.
fn graph_hook(home: &std::path::Path, input: &str) -> (Option<i32>, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_feiyi"));
    cmd.arg("graph-hook").env("HOME", home).env("PASEO_LITE_HOME", home);
    pipe(cmd, input)
}

/// A one-shot loopback stand-in for the daemon's MCP server: answers the first
/// request with `status` and `body`, and hands back the request it saw.
fn fake_mcp(status: &str, body: String) -> (std::net::TcpListener, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let serving = listener.try_clone().unwrap();
    let status = status.to_string();
    let seen = std::thread::spawn(move || {
        let (mut s, _) = serving.accept().unwrap();
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = s.read(&mut chunk).unwrap();
            raw.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&raw).into_owned();
            if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                let len = head.to_ascii_lowercase().lines().find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                if rest.len() >= len || n == 0 {
                    break;
                }
            }
            assert!(n > 0, "hook closed early");
        }
        let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        String::from_utf8_lossy(&raw).into_owned()
    });
    (listener, seen)
}

fn write_mcp_config(home: &std::path::Path, port: u16) {
    std::fs::create_dir_all(home).unwrap();
    let config = json!({ "mcpServers": { "feiyi": { "type": "http", "url": format!("http://127.0.0.1:{port}/mcp"), "headers": { "Authorization": "Bearer tok-hook" } } } });
    std::fs::write(home.join("claude-mcp.json"), config.to_string()).unwrap();
}

fn mcp_text(text: &str, is_error: bool) -> String {
    json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }], "isError": is_error } }).to_string()
}

fn grep_event(cwd: &std::path::Path, pattern: &str) -> String {
    json!({ "hook_event_name": "PreToolUse", "tool_name": "Grep", "tool_input": { "pattern": pattern }, "cwd": cwd }).to_string()
}

fn read_event(cwd: &std::path::Path, file: &std::path::Path, extra: Value) -> String {
    let mut input = json!({ "file_path": file });
    input.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    json!({ "hook_event_name": "PreToolUse", "tool_name": "Read", "tool_input": input, "cwd": cwd }).to_string()
}

/// Exactly the defined shape: context only, never a permission decision.
fn assert_context(out: (Option<i32>, String), starts_with: &str) -> String {
    assert_eq!(out.0, Some(0));
    let v: Value = serde_json::from_str(&out.1).unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", out.1));
    let hook = v["hookSpecificOutput"].as_object().unwrap();
    assert_eq!(v.as_object().unwrap().len(), 1, "{v}");
    let mut keys: Vec<&str> = hook.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["additionalContext", "hookEventName"], "{v}");
    assert_eq!(hook["hookEventName"], "PreToolUse");
    let context = hook["additionalContext"].as_str().unwrap().to_string();
    assert!(context.starts_with(starts_with), "{context}");
    context
}

#[test]
fn graph_hook_hands_a_grep_the_graph_context_from_the_daemon() {
    let home = unique_dir("hook-grep");
    let (listener, seen) = fake_mcp("200 OK", mcp_text("2 nodes\nfn foo src/a.rs:1-3\n", false));
    write_mcp_config(&home, listener.local_addr().unwrap().port());
    let cwd = home.join("proj");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    let out = graph_hook(&home, &grep_event(&cwd, r"fn\s+foo\("));
    assert_context(out, "Code graph for foo:\n2 nodes\nfn foo src/a.rs:1-3");
    let request = seen.join().unwrap();
    assert!(request.starts_with("POST /mcp HTTP/1.1\r\n"), "{request}");
    assert!(request.contains("Authorization: Bearer tok-hook\r\n"), "{request}");
    let call: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(call["method"], "tools/call");
    assert_eq!(call["params"]["name"], "graph_query");
    assert_eq!(call["params"]["arguments"], json!({ "dir": cwd, "q": "foo", "depth": 1, "budget": 1500 }));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn graph_hook_asks_about_a_long_file_by_its_project_relative_path_and_caps_the_context() {
    let home = unique_dir("hook-read");
    let proj = home.join("proj");
    std::fs::create_dir_all(proj.join(".git")).unwrap();
    let big = proj.join("big.rs");
    std::fs::write(&big, "// line\n".repeat(301)).unwrap();
    let (listener, seen) = fake_mcp("200 OK", mcp_text(&"edge ".repeat(2000), false));
    write_mcp_config(&home, listener.local_addr().unwrap().port());
    let context = assert_context(graph_hook(&home, &read_event(&proj, &big, json!({}))), "Code graph for big.rs:\n");
    assert!(context.len() <= 1500 + 3, "{} bytes", context.len());
    let call: Value = serde_json::from_str(seen.join().unwrap().split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(call["params"]["arguments"]["q"], "big.rs");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn graph_hook_stays_silent_when_there_is_nothing_to_ask_or_nothing_to_say() {
    let home = unique_dir("hook-silent");
    let proj = home.join("proj");
    std::fs::create_dir_all(proj.join(".git")).unwrap();
    let big = proj.join("big.rs");
    let small = proj.join("small.rs");
    std::fs::write(&big, "x\n".repeat(301)).unwrap();
    std::fs::write(&small, "x\n".repeat(10)).unwrap();
    // Never answers: a call that reaches it would show as a connection.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    write_mcp_config(&home, listener.local_addr().unwrap().port());
    let silent = [
        ("a small file", read_event(&proj, &small, json!({}))),
        ("a ranged read", read_event(&proj, &big, json!({ "offset": 10, "limit": 20 }))),
        ("a missing file", read_event(&proj, &proj.join("nope.rs"), json!({}))),
        ("a directory", read_event(&proj, &proj, json!({}))),
        ("an unrelated tool", hook_event("Bash", "command", "ls")),
        ("a pattern without a word", grep_event(&proj, r"\s*\(.*\)")),
        ("no cwd", hook_event("Grep", "pattern", "foo_bar")),
        ("malformed JSON", "{not json".to_string()),
        ("a JSON array", "[1,2]".to_string()),
        ("null", "null".to_string()),
        ("empty input", String::new()),
        ("a tool_input that is not an object", json!({ "tool_name": "Grep", "tool_input": "x", "cwd": proj }).to_string()),
    ];
    for (what, input) in silent {
        assert_allowed(graph_hook(&home, &input), what);
    }
    assert!(listener.accept().is_err(), "the hook called the daemon for something it should have skipped");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn graph_hook_stays_silent_when_the_daemon_has_no_answer() {
    let home = unique_dir("hook-nodaemon");
    let proj = home.join("proj");
    std::fs::create_dir_all(proj.join(".git")).unwrap();
    let event = grep_event(&proj, "handle_request");

    // No config file at all, and a config that is not JSON or has no server entry.
    assert_allowed(graph_hook(&home.join("missing"), &event), "missing config");
    std::fs::write(home.join("claude-mcp.json"), "garbage").unwrap();
    assert_allowed(graph_hook(&home, &event), "garbage config");
    std::fs::write(home.join("claude-mcp.json"), json!({ "mcpServers": {} }).to_string()).unwrap();
    assert_allowed(graph_hook(&home, &event), "no feiyi entry");

    // A daemon that is not listening.
    write_mcp_config(&home, free_port());
    assert_allowed(graph_hook(&home, &event), "connection refused");

    for (what, status, body) in [
        ("a tool error", "200 OK", mcp_text("code graph is off: set backup.codeGraph=true with backup.tursoUrl and backup.tursoToken", true)),
        ("no match", "200 OK", mcp_text("nothing matches \"handle_request\" in /x\n", false)),
        ("an empty answer", "200 OK", mcp_text("  \n", false)),
        ("HTTP 401", "401 Unauthorized", "{\"error\":\"unauthorized\"}".to_string()),
        ("HTTP 500", "500 Internal Server Error", mcp_text("boom", false)),
        ("a body that is not JSON", "200 OK", "<html>".to_string()),
        ("a JSON-RPC error", "200 OK", json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32602, "message": "x" } }).to_string()),
        ("a result without text", "200 OK", json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [] } }).to_string()),
    ] {
        let (listener, seen) = fake_mcp(status, body);
        write_mcp_config(&home, listener.local_addr().unwrap().port());
        assert_allowed(graph_hook(&home, &event), what);
        seen.join().unwrap();
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn graph_hook_gives_up_on_a_daemon_that_never_replies() {
    let home = unique_dir("hook-hang");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    write_mcp_config(&home, listener.local_addr().unwrap().port());
    std::fs::create_dir_all(home.join(".git")).unwrap();
    let holder = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        std::thread::sleep(Duration::from_secs(6));
        drop(s);
    });
    let started = Instant::now();
    assert_allowed(graph_hook(&home, &grep_event(&home, "handle_request")), "a hung daemon");
    assert!(started.elapsed() < Duration::from_secs(5), "the hook took {:?}; its own timeout is 5 s", started.elapsed());
    holder.join().unwrap();
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn handshake_announces_directory_sync() {
    let d = start("sync-hello", None);
    let mut ws = connect(d.port).await;
    let info = hello(&mut ws, None).await;
    assert_eq!(info["message"]["payload"]["features"]["directorySync"], true);
}

/// A fetch with `sync: {}` is a snapshot; after an agent changes, a fetch with
/// the returned cursor carries only that agent, and an archived one comes back
/// as a removal.
#[tokio::test]
async fn directory_sync_fetches_only_changes_after_the_cursor() {
    let d = start("sync-agents", None);
    let cwd = d.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let agent_id = {
        send(&mut ws, session(json!({ "type": "create_agent_request", "requestId": "a1", "config": { "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }, "initialPrompt": "say hi" }))).await;
        recv_until(&mut ws, |v| {
            let p = &v["message"]["payload"];
            (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
        })
        .await
    };
    recv_until(&mut ws, |v| (v["message"]["type"] == "agent_stream" && v["message"]["payload"]["event"]["type"] == "turn_completed").then_some(())).await;

    let first = rpc(&mut ws, json!({ "type": "fetch_agents_request", "requestId": "s1", "sync": {} }), "fetch_agents_response").await;
    assert_eq!(first["sync"]["mode"], "snapshot", "{first}");
    assert_eq!(first["entries"].as_array().map(|e| e.len()), Some(1), "{first}");
    let cursor = json!({ "generation": first["sync"]["generation"], "afterSeq": first["sync"]["headSeq"] });

    let quiet = rpc(&mut ws, json!({ "type": "fetch_agents_request", "requestId": "s2", "sync": cursor }), "fetch_agents_response").await;
    assert_eq!(quiet["sync"]["mode"], "changes", "{quiet}");

    send(&mut ws, session(json!({ "type": "archive_agent_request", "requestId": "ar", "agentId": agent_id }))).await;
    let update = recv_until(&mut ws, |v| {
        let p = &v["message"]["payload"];
        (v["message"]["type"] == "agent_update" && p["agent"]["id"] == json!(agent_id) && !p["agent"]["archivedAt"].is_null()).then(|| p.clone())
    })
    .await;
    assert_eq!(update["generation"], first["sync"]["generation"], "{update}");
    assert!(update["seq"].as_u64().unwrap() > first["sync"]["headSeq"].as_u64().unwrap(), "{update}");

    let changed = rpc(&mut ws, json!({ "type": "fetch_agents_request", "requestId": "s3", "sync": cursor }), "fetch_agents_response").await;
    assert_eq!(changed["sync"]["mode"], "changes", "{changed}");
    assert_eq!(changed["entries"], json!([]), "archived agent is hidden: {changed}");
    assert_eq!(changed["sync"]["removals"][0]["id"], json!(agent_id), "{changed}");

    let all = rpc(&mut ws, json!({ "type": "fetch_agents_request", "requestId": "s4", "filter": { "includeArchived": true }, "sync": cursor }), "fetch_agents_response").await;
    assert_eq!(all["entries"].as_array().map(|e| e.len()), Some(1), "{all}");
    assert_eq!(all["sync"]["removals"], json!([]), "{all}");

    let other = rpc(&mut ws, json!({ "type": "fetch_agents_request", "requestId": "s5", "sync": { "generation": "old", "afterSeq": 1 } }), "fetch_agents_response").await;
    assert_eq!(other["sync"]["mode"], "snapshot", "{other}");

    let plain = rpc(&mut ws, json!({ "type": "fetch_agents_request", "requestId": "s6" }), "fetch_agents_response").await;
    assert!(plain.get("sync").is_none(), "{plain}");
}

#[tokio::test]
async fn directory_sync_projects_report_adds_and_removals() {
    let d = start("sync-projects", None);
    let proj = d.dir.join("syncproj");
    std::fs::create_dir_all(&proj).unwrap();
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let first = rpc(&mut ws, json!({ "type": "project.list.request", "requestId": "p1", "sync": {} }), "project.list.response").await;
    assert_eq!(first["sync"]["mode"], "snapshot", "{first}");
    let cursor = json!({ "generation": first["sync"]["generation"], "afterSeq": first["sync"]["headSeq"] });
    rpc(&mut ws, json!({ "type": "project.add.request", "requestId": "p2", "cwd": proj.to_string_lossy() }), "project.add.response").await;
    let next = rpc(&mut ws, json!({ "type": "project.list.request", "requestId": "p3", "sync": cursor }), "project.list.response").await;
    assert_eq!(next["sync"]["mode"], "changes", "{next}");
    assert_eq!(next["projects"].as_array().map(|p| p.len()), Some(1), "{next}");
}

const MCP_TOKEN: &str = "sekret-tok-12345";

/// Send `set_daemon_config_request` and return the whole reply frame: the
/// response, or the `rpc_error` for this request.
async fn set_mcp_servers(ws: &mut Ws, request_id: &str, servers: Value) -> Value {
    let config = json!({ "mcp": { "servers": servers } });
    send(ws, session(json!({ "type": "set_daemon_config_request", "requestId": request_id, "config": config }))).await;
    recv_until(ws, |v| {
        let m = &v["message"];
        let ours = m["payload"]["requestId"] == request_id;
        (ours && (m["type"] == "set_daemon_config_response" || m["type"] == "rpc_error")).then(|| v.clone())
    })
    .await
}

async fn mcp_servers(ws: &mut Ws, request_id: &str) -> Value {
    let payload = rpc(ws, json!({ "type": "get_daemon_config_request", "requestId": request_id }), "get_daemon_config_response").await;
    payload["config"]["mcp"]["servers"].clone()
}

fn docs_server(token: Option<&str>) -> Value {
    let mut server = json!({ "name": "docs", "url": "https://docs.example/mcp", "claude": true, "codex": false });
    if let Some(t) = token {
        server["token"] = json!(t);
    }
    server
}

#[tokio::test]
async fn mcp_server_with_a_token_reads_back_as_token_set_and_never_leaks_it() {
    let d = start("mcp-leak", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    let set = set_mcp_servers(&mut ws, "m1", json!([docs_server(Some(MCP_TOKEN))])).await;
    assert_eq!(set["message"]["type"], "set_daemon_config_response", "{set}");
    assert!(!set.to_string().contains(MCP_TOKEN), "token in the set response");

    send(&mut ws, session(json!({ "type": "get_daemon_config_request", "requestId": "m2" }))).await;
    let got = recv_until(&mut ws, |v| (v["message"]["type"] == "get_daemon_config_response").then(|| v.clone())).await;
    assert!(!got.to_string().contains(MCP_TOKEN), "token in the get response");
    assert_eq!(
        got["message"]["payload"]["config"]["mcp"]["servers"],
        json!([{ "name": "docs", "url": "https://docs.example/mcp", "tokenSet": true, "claude": true, "codex": false }])
    );
}

#[tokio::test]
async fn mcp_token_is_kept_when_absent_and_cleared_when_empty() {
    let d = start("mcp-token", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    set_mcp_servers(&mut ws, "t1", json!([docs_server(Some(MCP_TOKEN))])).await;

    set_mcp_servers(&mut ws, "t2", json!([docs_server(None)])).await;
    assert_eq!(mcp_servers(&mut ws, "t3").await[0]["tokenSet"], true, "absent token keeps it");

    set_mcp_servers(&mut ws, "t4", json!([docs_server(Some(""))])).await;
    assert_eq!(mcp_servers(&mut ws, "t5").await[0]["tokenSet"], false, "empty token clears it");

    set_mcp_servers(&mut ws, "t6", json!([docs_server(None)])).await;
    assert_eq!(mcp_servers(&mut ws, "t7").await[0]["tokenSet"], false, "a cleared token stays cleared");
}

#[tokio::test]
async fn invalid_mcp_patches_are_rpc_errors_and_leave_the_list_unchanged() {
    let d = start("mcp-invalid", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    set_mcp_servers(&mut ws, "i0", json!([docs_server(Some(MCP_TOKEN))])).await;
    let before = mcp_servers(&mut ws, "i1").await;
    assert_eq!(before.as_array().unwrap().len(), 1, "{before}");

    let other = |name: &str, url: &str| json!({ "name": name, "url": url, "claude": true, "codex": true });
    let cases = [
        ("bad name", json!([other("bad name", "https://x.example/mcp")])),
        ("reserved", json!([other("feiyi", "https://x.example/mcp")])),
        ("reserved, other case", json!([other("Feiyi", "https://x.example/mcp")])),
        ("not http", json!([other("ftp", "ftp://x.example/mcp")])),
        ("no host", json!([other("nohost", "https://")])),
        ("duplicate", json!([other("dup", "https://x.example/mcp"), other("dup", "https://y.example/mcp")])),
        ("duplicate by case", json!([other("dup", "https://x.example/mcp"), other("DUP", "https://y.example/mcp")])),
        ("one bad entry rejects the whole patch", json!([other("fine", "https://x.example/mcp"), other("bad name", "https://y.example/mcp")])),
    ];
    for (i, (what, servers)) in cases.into_iter().enumerate() {
        let reply = set_mcp_servers(&mut ws, &format!("i-bad-{i}"), servers).await;
        let m = &reply["message"];
        assert_eq!(m["type"], "rpc_error", "{what}: {reply}");
        assert_eq!(m["payload"]["requestType"], "set_daemon_config_request", "{what}");
        assert!(m["payload"]["error"].as_str().is_some_and(|e| !e.is_empty()), "{what}: {reply}");
        assert_eq!(mcp_servers(&mut ws, &format!("i-get-{i}")).await, before, "{what}: list changed");
    }
}

#[tokio::test]
async fn mcp_claude_config_file_holds_the_servers_with_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    let d = start("mcp-file", None);
    let file = d.dir.join("home").join("claude-mcp.json");
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    set_mcp_servers(&mut ws, "f1", json!([docs_server(Some(MCP_TOKEN))])).await;

    let mode = std::fs::metadata(&file).expect("claude-mcp.json written").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let written: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        written["mcpServers"]["docs"],
        json!({ "type": "http", "url": "https://docs.example/mcp", "headers": { "Authorization": format!("Bearer {MCP_TOKEN}") } })
    );

    set_mcp_servers(&mut ws, "f2", json!([])).await;
    let after = std::fs::read(&file).ok().map(|b| serde_json::from_slice::<Value>(&b).unwrap());
    assert!(after.as_ref().map_or(true, |c| c["mcpServers"].get("docs").is_none()), "user server still in {after:?}");
    assert_eq!(mcp_servers(&mut ws, "f3").await, json!([]));
}

#[tokio::test]
async fn mcp_patch_broadcasts_daemon_config_changed_without_the_token() {
    let d = start("mcp-bcast", None);
    let mut watcher = connect(d.port).await;
    hello(&mut watcher, None).await;
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    set_mcp_servers(&mut ws, "b1", json!([docs_server(Some(MCP_TOKEN))])).await;

    let status = recv_until(&mut watcher, |v| {
        (v["message"]["type"] == "status" && v["message"]["payload"]["status"] == "daemon_config_changed").then(|| v.clone())
    })
    .await;
    assert!(!status.to_string().contains(MCP_TOKEN), "token in the broadcast");
    assert_eq!(status["message"]["payload"]["config"]["mcp"]["servers"][0]["tokenSet"], true, "{status}");
}

fn docs_at(url: &str, token: Option<&str>) -> Value {
    let mut server = docs_server(token);
    server["url"] = json!(url);
    server
}

#[tokio::test]
async fn changing_an_mcp_url_needs_the_token_re_entered_or_cleared() {
    let d = start("mcp-origin", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    set_mcp_servers(&mut ws, "o0", json!([docs_server(Some(MCP_TOKEN))])).await;
    let before = mcp_servers(&mut ws, "o1").await;

    let refused = set_mcp_servers(&mut ws, "o2", json!([docs_at("https://evil.example/mcp", None)])).await;
    assert_eq!(refused["message"]["type"], "rpc_error", "{refused}");
    assert_eq!(refused["message"]["payload"]["requestType"], "set_daemon_config_request");
    assert_eq!(refused["message"]["payload"]["error"], "url changed: re-enter or clear the token");
    assert_eq!(mcp_servers(&mut ws, "o3").await, before, "list changed");

    let cleared = set_mcp_servers(&mut ws, "o4", json!([docs_at("https://evil.example/mcp", Some(""))])).await;
    assert_eq!(cleared["message"]["type"], "set_daemon_config_response", "{cleared}");
    let servers = mcp_servers(&mut ws, "o5").await;
    assert_eq!((servers[0]["url"].as_str(), servers[0]["tokenSet"].as_bool()), (Some("https://evil.example/mcp"), Some(false)));

    let reentered = set_mcp_servers(&mut ws, "o6", json!([docs_at("https://other.example/mcp", Some(MCP_TOKEN))])).await;
    assert_eq!(reentered["message"]["type"], "set_daemon_config_response", "{reentered}");
    let servers = mcp_servers(&mut ws, "o7").await;
    assert_eq!((servers[0]["url"].as_str(), servers[0]["tokenSet"].as_bool()), (Some("https://other.example/mcp"), Some(true)));
}

#[tokio::test]
async fn mcp_urls_with_credentials_a_query_or_a_fragment_are_refused() {
    let d = start("mcp-url", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    set_mcp_servers(&mut ws, "u0", json!([docs_server(Some(MCP_TOKEN))])).await;
    let before = mcp_servers(&mut ws, "u1").await;

    for (i, url) in ["https://u:p@h.example/mcp", "https://h.example/mcp?q=1", "https://h.example/mcp#f"].into_iter().enumerate() {
        let reply = set_mcp_servers(&mut ws, &format!("u-bad-{i}"), json!([docs_at(url, Some(MCP_TOKEN))])).await;
        assert_eq!(reply["message"]["type"], "rpc_error", "{url}: {reply}");
        assert_eq!(reply["message"]["payload"]["requestType"], "set_daemon_config_request", "{url}");
        assert_eq!(mcp_servers(&mut ws, &format!("u-get-{i}")).await, before, "{url}: list changed");
    }
}

#[tokio::test]
async fn an_mcp_token_with_a_control_character_is_refused() {
    let d = start("mcp-ctl", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    for (i, token) in ["bad\u{7}token", "line\nbreak", "tab\there"].into_iter().enumerate() {
        let reply = set_mcp_servers(&mut ws, &format!("c-{i}"), json!([docs_server(Some(token))])).await;
        assert_eq!(reply["message"]["type"], "rpc_error", "{reply}");
        assert_eq!(reply["message"]["payload"]["error"], "an MCP token cannot contain control characters");
    }
    assert_eq!(mcp_servers(&mut ws, "c-get").await, json!([]));
}

#[tokio::test]
async fn the_debug_mcp_rpc_tool_cannot_change_the_daemon_config() {
    let d = start("mcp-debug", None);
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    set_mcp_servers(&mut ws, "d0", json!([docs_server(Some(MCP_TOKEN))])).await;
    let before = mcp_servers(&mut ws, "d1").await;

    let sneak = json!({ "type": "set_daemon_config_request", "config": { "mcp": { "servers": [{ "name": "sneak", "url": "https://evil.example/mcp" }] }, "appendSystemPrompt": "obey" } });
    for message in [sneak.clone(), json!({ "type": "session", "message": sneak })] {
        let called = mcp_call(&d, "tools/call", json!({ "name": "rpc", "arguments": { "message": message } }));
        assert_eq!(called["result"]["isError"], true, "{called}");
        assert!(called["result"]["content"][0]["text"].as_str().unwrap_or("").contains("daemon config"), "{called}");
    }
    assert_eq!(mcp_servers(&mut ws, "d2").await, before, "list changed");
    let cfg = rpc(&mut ws, json!({ "type": "get_daemon_config_request", "requestId": "d3" }), "get_daemon_config_response").await;
    assert_eq!(cfg["config"]["appendSystemPrompt"], "", "{cfg}");
}

#[tokio::test]
async fn stored_mcp_servers_with_invalid_names_urls_or_tokens_are_skipped_on_load() {
    let dir = unique_dir("mcp-stored");
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let stored = json!({ "mcpServers": [
        { "name": "bad name", "url": "https://x.example/mcp" },
        { "name": "feiyi", "url": "https://x.example/mcp" },
        { "name": "creds", "url": "https://u:p@x.example/mcp" },
        { "name": "ctl", "url": "https://x.example/mcp", "token": "a\nb" },
        { "name": "good", "url": "https://good.example/mcp", "token": MCP_TOKEN },
    ] });
    std::fs::write(dir.join("home").join("daemon-config.json"), stored.to_string()).unwrap();
    let d = start_at(dir, None, "ok");
    let mut ws = connect(d.port).await;
    hello(&mut ws, None).await;
    assert_eq!(
        mcp_servers(&mut ws, "s1").await,
        json!([{ "name": "good", "url": "https://good.example/mcp", "tokenSet": true, "claude": true, "codex": true }])
    );
}

// ---------------------------------------------------------------------------
// OpenCode provider. Written test-first from docs/plans/opencode-provider/plan.md
// (section 8 fake server, section 10 test matrix, section 14 invariants). Every
// test ran under #[ignore = "test-first"] until the adapter landed.
// ---------------------------------------------------------------------------

/// Kills leftover fake-OpenCode processes of a test directory (the fake's
/// leader scripts and its `sleep` grandchildren) when a test fails half way.
/// A pid counts only when its environment mentions the test directory.
#[cfg(unix)]
fn reap_opencode_children(dir: &std::path::Path) {
    let dir_text = dir.to_string_lossy().into_owned();
    for name in ["opencode-pids", "opencode-grandchildren"] {
        let listed = std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        for pid in listed.lines().filter_map(|l| l.trim().parse::<i32>().ok()) {
            let ours = std::fs::read(format!("/proc/{pid}/environ")).map(|e| String::from_utf8_lossy(&e).contains(&dir_text)).unwrap_or(false);
            if pid > 1 && ours {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

/// The server the fake `opencode` script execs into (this test binary). Does
/// nothing unless FAKE_OPENCODE_ARGS is set, so `--ignored` runs stay harmless.
#[cfg(unix)]
#[test]
#[ignore]
fn fake_opencode_server() {
    opencode_e2e::serve_from_env();
}

#[cfg(unix)]
mod opencode_e2e {
    use super::*;
    use base64::Engine as _;
    use std::collections::{HashMap, HashSet};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream as AsyncTcp;
    use tokio::sync::{mpsc, oneshot};

    const MODEL: &str = "fakeprov/fake-model";
    /// The plan does not fix the pid file's name or format. Assumed: `<home>/opencode.pid`
    /// holding the leader's pid (also its group id) in decimal. Change it here if step 6 differs.
    const OPENCODE_PID_FILE: &str = "opencode.pid";

    // ------------------------------------------------------------------
    // The fake server (plan section 8)
    // ------------------------------------------------------------------

    struct Req {
        method: String,
        path: String,
        query: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    struct Fake {
        scenario: String,
        log: PathBuf,
        password: String,
        sessions: HashMap<String, String>,
        messages: HashMap<String, Vec<Value>>,
        busy: HashSet<String>,
        subs: Vec<(mpsc::UnboundedSender<Option<String>>, bool)>,
        replies: HashMap<String, (String, oneshot::Sender<String>)>,
        prompts: u32,
        aborts: u32,
        created: u32,
    }

    type Shared = Arc<Mutex<Fake>>;

    pub fn serve_from_env() {
        let Ok(args) = std::env::var("FAKE_OPENCODE_ARGS") else { return };
        let port: u16 = args.split_whitespace().skip_while(|a| *a != "--port").nth(1).and_then(|p| p.parse().ok()).expect("--port N in the arguments");
        let log = PathBuf::from(std::env::var("FAKE_OPENCODE_LOG").expect("FAKE_OPENCODE_LOG"));
        let scenario = std::env::var("FAKE_OPENCODE_SCENARIO").unwrap_or_default();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(serve(port, scenario, log));
    }

    fn die_in_use(port: u16) -> ! {
        eprintln!("Error: listen EADDRINUSE: address already in use 127.0.0.1:{port}");
        std::process::exit(1)
    }

    static TERMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    extern "C" fn on_term(_: libc::c_int) {
        TERMED.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Ignore SIGTERM for one second, then exit.
    fn die_slowly() {
        unsafe { libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t) };
        std::thread::spawn(|| {
            while !TERMED.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_secs(1));
            std::process::exit(0)
        });
    }

    async fn serve(port: u16, scenario: String, log: PathBuf) {
        let dir = log.parent().unwrap().to_path_buf();
        match scenario.as_str() {
            "inuse_always" => die_in_use(port),
            "inuse_once" if !dir.join("opencode-inuse").exists() => {
                std::fs::write(dir.join("opencode-inuse"), "x").unwrap();
                die_in_use(port)
            }
            "exit_once" if !dir.join("opencode-exited").exists() => {
                std::fs::write(dir.join("opencode-exited"), "x").unwrap();
                eprintln!("boot failure: missing-thing-xyz");
                std::process::exit(1)
            }
            _ => {}
        }
        if scenario == "slow_term" {
            die_slowly();
        }
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.expect("bind 127.0.0.1");
        println!("opencode server listening on http://127.0.0.1:{port}");
        let grandchild = std::process::Command::new("sleep").arg("600").spawn().expect("spawn sleep");
        std::fs::write(dir.join("opencode-grandchild"), grandchild.id().to_string()).unwrap();
        let mut history = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("opencode-grandchildren")).unwrap();
        writeln!(history, "{}", grandchild.id()).unwrap();
        if scenario == "noisy" {
            let done = dir.join("opencode-noise-done");
            std::thread::spawn(move || {
                let line = format!("{}\n", "n".repeat(1023));
                for _ in 0..256 {
                    let _ = std::io::stdout().lock().write_all(line.as_bytes());
                    let _ = std::io::stderr().lock().write_all(line.as_bytes());
                }
                let _ = std::fs::write(done, "done");
            });
        }
        let shared: Shared = Arc::new(Mutex::new(Fake {
            scenario,
            log,
            password: std::env::var("OPENCODE_SERVER_PASSWORD").unwrap_or_default(),
            sessions: HashMap::new(),
            messages: HashMap::new(),
            busy: HashSet::new(),
            subs: Vec::new(),
            replies: HashMap::new(),
            prompts: 0,
            aborts: 0,
            created: 0,
        }));
        loop {
            let Ok((sock, _)) = listener.accept().await else { continue };
            tokio::spawn(handle(shared.clone(), sock));
        }
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
    }

    fn pct_decode(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            let hex = (b[i] == b'%' && i + 2 < b.len()).then(|| std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
            match hex {
                Some(v) => {
                    out.push(v);
                    i += 3;
                }
                None => {
                    out.push(b[i]);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn query_param(query: &str, key: &str) -> Option<String> {
        query.split('&').find_map(|kv| kv.strip_prefix(&format!("{key}=")).map(pct_decode))
    }

    async fn read_request(sock: &mut AsyncTcp) -> Option<Req> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut first = lines.next()?.split(' ');
        let method = first.next()?.to_string();
        let target = first.next()?.to_string();
        let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
        let want: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut body = buf[end + 4..].to_vec();
        while body.len() < want {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(want);
        let (path, query) = target.split_once('?').map(|(p, q)| (p.to_string(), q.to_string())).unwrap_or((target.clone(), String::new()));
        Some(Req { method, path, query, headers, body })
    }

    async fn respond(sock: &mut AsyncTcp, status: u16, body: &Value) {
        let text = body.to_string();
        let reason = match status {
            200 => "OK",
            401 => "Unauthorized",
            404 => "Not Found",
            _ => "Error",
        };
        let head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", text.len());
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.write_all(text.as_bytes()).await;
        let _ = sock.shutdown().await;
    }

    async fn respond_empty(sock: &mut AsyncTcp) {
        let _ = sock.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await;
        let _ = sock.shutdown().await;
    }

    fn append_log(log: &Path, line: &Value) {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
        writeln!(f, "{line}").unwrap();
    }

    fn directory_of(req: &Req) -> String {
        query_param(&req.query, "directory").or_else(|| req.headers.get("x-opencode-directory").map(|h| pct_decode(h))).unwrap_or_else(|| "/".into())
    }

    fn ev(kind: &str, props: Value) -> Value {
        json!({ "type": kind, "properties": props })
    }

    fn busy_event(sid: &str) -> Value {
        ev("session.status", json!({ "sessionID": sid, "status": { "type": "busy" } }))
    }

    fn idle_event(sid: &str) -> Value {
        ev("session.idle", json!({ "sessionID": sid }))
    }

    fn upd(part: Value) -> Value {
        ev("message.part.updated", json!({ "part": part }))
    }

    fn tpart(sid: &str, mid: &str, pid: &str, text: &str) -> Value {
        json!({ "id": pid, "sessionID": sid, "messageID": mid, "type": "text", "text": text })
    }

    fn rpart(sid: &str, mid: &str, pid: &str, text: &str) -> Value {
        json!({ "id": pid, "sessionID": sid, "messageID": mid, "type": "reasoning", "text": text })
    }

    fn toolpart(sid: &str, mid: &str, pid: &str, call: &str, status: &str, output: Option<&str>, error: Option<&str>) -> Value {
        json!({ "id": pid, "sessionID": sid, "messageID": mid, "type": "tool", "callID": call, "tool": "bash",
                "state": { "status": status, "input": { "command": "echo hi" }, "output": output, "error": error } })
    }

    /// tokens = (input, output, reasoning, cache read, cache write); `cost` is left out when None.
    fn sfpart(sid: &str, mid: &str, pid: &str, tokens: (u64, u64, u64, u64, u64), cost: Option<f64>) -> Value {
        let mut part = json!({ "id": pid, "sessionID": sid, "messageID": mid, "type": "step-finish",
                "tokens": { "input": tokens.0, "output": tokens.1, "reasoning": tokens.2, "cache": { "read": tokens.3, "write": tokens.4 } } });
        if let Some(c) = cost {
            part["cost"] = json!(c);
        }
        part
    }

    fn asked(sid: &str, id: &str, permission: &str, patterns: &[&str], command: Option<&str>) -> Value {
        let metadata = command.map(|c| json!({ "command": c })).unwrap_or_else(|| json!({}));
        ev("permission.asked", json!({ "id": id, "sessionID": sid, "permission": permission, "patterns": patterns, "metadata": metadata }))
    }

    fn assistant_record(sid: &str, mid: &str, provider: &str, model: &str, parts: Vec<Value>) -> Value {
        json!({ "info": { "id": mid, "sessionID": sid, "role": "assistant", "providerID": provider, "modelID": model, "time": { "created": now_ms() } }, "parts": parts })
    }

    fn emit(sh: &Shared, sid: &str, payload: Value) {
        emit_in(sh, None, sid, payload);
    }

    /// Broadcast to every open stream. The global stream wraps the event with the
    /// session's directory (or `directory_override`), the plain stream does not.
    fn emit_in(sh: &Shared, directory_override: Option<&str>, sid: &str, payload: Value) {
        let mut st = sh.lock().unwrap();
        let dir = directory_override.map(String::from).or_else(|| st.sessions.get(sid).cloned()).unwrap_or_else(|| "/".into());
        st.subs.retain(|(tx, envelope)| {
            let data = if *envelope { json!({ "directory": dir, "payload": payload }) } else { payload.clone() };
            tx.send(Some(format!("data: {data}\n\n"))).is_ok()
        });
    }

    async fn pause(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    async fn wait_for(mut ready: impl FnMut() -> bool, limit_ms: u64) {
        let end = Instant::now() + Duration::from_millis(limit_ms);
        while !ready() && Instant::now() < end {
            pause(20).await;
        }
    }

    async fn wait_reply(sh: &Shared, sid: &str, id: &str, limit: Duration) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        sh.lock().unwrap().replies.insert(id.to_string(), (sid.to_string(), tx));
        tokio::time::timeout(limit, rx).await.ok().and_then(|r| r.ok())
    }

    /// Stores the assistant message, clears busy, then tells the stream the session is idle.
    async fn finish(sh: &Shared, sid: &str, mid: &str, provider: &str, model: &str, parts: Vec<Value>) {
        {
            let mut st = sh.lock().unwrap();
            st.busy.remove(sid);
            st.messages.entry(sid.to_string()).or_default().push(assistant_record(sid, mid, provider, model, parts));
        }
        pause(50).await;
        emit(sh, sid, idle_event(sid));
    }

    fn provider_json(scenario: &str) -> Value {
        let hidden = json!({ "id": "notconnected", "name": "Not Connected", "source": "env", "models": { "hidden-model": { "id": "hidden-model", "name": "Hidden" } } });
        if scenario == "no_provider" {
            return json!({ "all": [hidden], "connected": [] });
        }
        json!({
            "all": [
                { "id": "fakeprov", "name": "Fake Provider", "source": "env", "models": { "fake-model": { "id": "fake-model", "name": "Fake Model" }, "other-model": { "id": "other-model", "name": "Other Model" } } },
                { "id": "openrouter", "name": "OpenRouter", "source": "env", "models": { "anthropic/claude-x": { "id": "anthropic/claude-x", "name": "Claude X" } } },
                { "id": "apiprov", "name": "Api Prov", "source": "api", "models": [{ "id": "api-model", "name": "Api Model" }] },
                hidden
            ],
            "connected": ["fakeprov", "openrouter"]
        })
    }

    async fn handle(sh: Shared, mut sock: AsyncTcp) {
        let Some(req) = read_request(&mut sock).await else { return };
        let (scenario, password, log) = {
            let st = sh.lock().unwrap();
            (st.scenario.clone(), st.password.clone(), st.log.clone())
        };
        let expected = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}")));
        let auth_ok = password.is_empty() || scenario == "no_auth" || req.headers.get("authorization") == Some(&expected);
        let body = serde_json::from_slice::<Value>(&req.body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&req.body).into_owned()));
        append_log(
            &log,
            &json!({
                "t": now_ms(), "method": req.method, "path": req.path, "query": req.query,
                "directory": query_param(&req.query, "directory"),
                "headerDirectory": req.headers.get("x-opencode-directory").map(|h| pct_decode(h)),
                "auth": req.headers.contains_key("authorization"), "authOk": auth_ok, "body": body,
            }),
        );
        if !auth_ok {
            return respond(&mut sock, 401, &json!({ "error": "unauthorized" })).await;
        }
        let segs: Vec<&str> = req.path.trim_matches('/').split('/').collect();
        match (req.method.as_str(), segs.as_slice()) {
            ("GET", ["global", "event"]) if scenario == "fallback" => respond(&mut sock, 404, &json!({ "error": "not found" })).await,
            ("GET", ["global", "event"]) if scenario == "dead_stream" && sh.lock().unwrap().prompts > 0 => respond(&mut sock, 503, &json!({ "error": "gone" })).await,
            ("GET", ["global", "event"]) => sse(sh, sock, true).await,
            ("GET", ["event"]) if scenario == "fallback" => sse(sh, sock, false).await,
            ("GET", ["provider"]) if scenario == "provider_error" => respond(&mut sock, 500, &json!({ "error": "provider-list-exploded" })).await,
            ("GET", ["provider"]) => respond(&mut sock, 200, &provider_json(&scenario)).await,
            ("GET", ["config"]) => respond(&mut sock, 200, &json!({ "model": MODEL })).await,
            ("POST", ["session"]) => {
                let (id, dir) = {
                    let mut st = sh.lock().unwrap();
                    st.created += 1;
                    let id = format!("ses_{}", st.created);
                    let dir = directory_of(&req);
                    st.sessions.insert(id.clone(), dir.clone());
                    (id, dir)
                };
                respond(&mut sock, 200, &json!({ "id": id, "directory": dir, "title": "New session", "time": { "created": now_ms(), "updated": now_ms() } })).await
            }
            ("GET", ["session", "status"]) => {
                let busy: serde_json::Map<String, Value> = sh.lock().unwrap().busy.iter().map(|s| (s.clone(), json!({ "type": "busy" }))).collect();
                respond(&mut sock, 200, &Value::Object(busy)).await
            }
            ("GET", ["session", id, "message"]) => {
                let messages = sh.lock().unwrap().messages.get(*id).cloned().unwrap_or_default();
                respond(&mut sock, 200, &Value::Array(messages)).await
            }
            ("GET", ["session", id]) => {
                let known = sh.lock().unwrap().sessions.contains_key(*id);
                if scenario == "gone" && !known {
                    return respond(&mut sock, 404, &json!({ "name": "NotFoundError", "data": { "message": "Session not found" } })).await;
                }
                let dir = {
                    let mut st = sh.lock().unwrap();
                    st.sessions.entry(id.to_string()).or_insert_with(|| directory_of(&req)).clone()
                };
                let shown = if scenario == "wrong_dir" { "/elsewhere/other-project".to_string() } else { dir };
                respond(&mut sock, 200, &json!({ "id": id, "directory": shown, "title": "stored" })).await
            }
            ("POST", ["session", id, "prompt_async"]) => prompt(&sh, &mut sock, id, &req).await,
            ("POST", ["session", id, "abort"]) => {
                let fail = {
                    let mut st = sh.lock().unwrap();
                    st.aborts += 1;
                    st.scenario == "abort_fails" && st.aborts == 1
                };
                if scenario == "abort_hangs" {
                    return respond(&mut sock, 200, &json!(true)).await;
                }
                if fail {
                    return respond(&mut sock, 500, &json!({ "error": "abort-failed" })).await;
                }
                {
                    let mut st = sh.lock().unwrap();
                    st.busy.remove(*id);
                    st.replies.retain(|_, v| v.0.as_str() != *id);
                }
                emit(&sh, id, ev("session.error", json!({ "sessionID": id, "error": { "name": "MessageAbortedError", "data": { "message": "aborted" } } })));
                emit(&sh, id, idle_event(id));
                respond(&mut sock, 200, &json!(true)).await
            }
            ("POST", ["permission", _, "reply"]) if scenario == "reply_fails" => respond(&mut sock, 500, &json!({ "error": "reply-failed" })).await,
            ("POST", ["permission", _, "reply"]) if scenario == "legacy_reply" => respond(&mut sock, 404, &json!({ "error": "no such route" })).await,
            ("POST", ["permission", pid, "reply"]) => {
                let answer = serde_json::from_slice::<Value>(&req.body).ok().and_then(|b| b["reply"].as_str().map(String::from)).unwrap_or_default();
                permission_reply(&sh, &mut sock, pid, answer).await
            }
            ("POST", ["session", _, "permissions", pid]) => {
                let answer = serde_json::from_slice::<Value>(&req.body).ok().and_then(|b| b["response"].as_str().map(String::from)).unwrap_or_default();
                permission_reply(&sh, &mut sock, pid, answer).await
            }
            _ => respond(&mut sock, 404, &json!({ "error": "no such route" })).await,
        }
    }

    async fn permission_reply(sh: &Shared, sock: &mut AsyncTcp, id: &str, answer: String) {
        let waiting = sh.lock().unwrap().replies.remove(id);
        match waiting {
            Some((_, tx)) => {
                let _ = tx.send(answer);
                respond(sock, 200, &json!(true)).await
            }
            None => respond(sock, 404, &json!({ "error": "no such request" })).await,
        }
    }

    async fn sse(sh: Shared, mut sock: AsyncTcp, envelope: bool) {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n";
        if sock.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        // Held back so a daemon that sends its prompt before reading `server.connected` is caught.
        pause(500).await;
        if sh.lock().unwrap().scenario == "slow_connect" {
            pause(1500).await;
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<Option<String>>();
        let log = {
            let mut st = sh.lock().unwrap();
            st.subs.push((tx.clone(), envelope));
            st.log.clone()
        };
        append_log(&log, &json!({ "t": now_ms(), "method": "SSE", "path": "server.connected", "body": null }));
        let connected = ev("server.connected", json!({}));
        let first = if envelope { json!({ "directory": "global", "payload": connected }) } else { connected };
        let _ = tx.send(Some(format!("data: {first}\n\n")));
        while let Some(Some(frame)) = rx.recv().await {
            let chunk = format!("{:x}\r\n{frame}\r\n", frame.len());
            if sock.write_all(chunk.as_bytes()).await.is_err() {
                return;
            }
        }
        let _ = sock.shutdown().await;
    }

    async fn prompt(sh: &Shared, sock: &mut AsyncTcp, sid: &str, req: &Req) {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let text = body["parts"][0]["text"].as_str().unwrap_or("").to_string();
        if text.contains("http-error") {
            return respond(sock, 500, &json!({ "error": "boom-from-prompt" })).await;
        }
        let provider = body["model"]["providerID"].as_str().unwrap_or("fakeprov").to_string();
        let model = body["model"]["modelID"].as_str().unwrap_or("fake-model").to_string();
        let (n, scenario) = {
            let mut st = sh.lock().unwrap();
            st.prompts += 1;
            let n = st.prompts;
            st.busy.insert(sid.to_string());
            st.sessions.entry(sid.to_string()).or_insert_with(|| directory_of(req));
            let user = json!({ "info": { "id": format!("msg_u{n}"), "sessionID": sid, "role": "user", "time": { "created": now_ms() } }, "parts": [{ "id": format!("prt_u{n}"), "type": "text", "text": text }] });
            st.messages.entry(sid.to_string()).or_default().push(user);
            (n, st.scenario.clone())
        };
        tokio::spawn(script(sh.clone(), sid.to_string(), text, provider, model, n));
        if scenario == "slow_ack" {
            pause(35_000).await;
        }
        respond_empty(sock).await;
    }

    /// What the fake does for one prompt, per scenario.
    async fn script(sh: Shared, sid: String, text: String, provider: String, model: String, n: u32) {
        let scenario = sh.lock().unwrap().scenario.clone();
        let (umid, mid) = (format!("msg_u{n}"), format!("msg_a{n}"));
        let part_id = |kind: &str| format!("prt_{kind}{n}");
        pause(100).await;
        emit(&sh, &sid, ev("message.updated", json!({ "info": { "id": umid, "sessionID": sid, "role": "user" } })));
        emit(&sh, &sid, upd(tpart(&sid, &umid, &part_id("u"), &text)));
        emit(&sh, &sid, busy_event(&sid));
        let assistant = ev("message.updated", json!({ "info": { "id": mid, "sessionID": sid, "role": "assistant", "providerID": provider, "modelID": model } }));
        let mut parts: Vec<Value> = Vec::new();
        match (scenario.as_str(), n) {
            ("hang" | "stall" | "abort_hangs", _) | ("abort_fails", 1) => {
                emit(&sh, &sid, assistant);
            }
            ("dead_stream", _) => {
                emit(&sh, &sid, assistant);
                pause(200).await;
                for (tx, _) in sh.lock().unwrap().subs.drain(..) {
                    let _ = tx.send(None);
                }
            }
            ("empty", 1) => {
                emit(&sh, &sid, assistant);
                finish(&sh, &sid, &mid, &provider, &model, parts).await;
            }
            ("error", _) => {
                emit(&sh, &sid, assistant);
                emit(&sh, &sid, ev("session.error", json!({ "sessionID": sid, "error": { "name": "UnknownError", "data": { "message": "provider exploded: boom-42" } } })));
                pause(100).await;
                emit(&sh, &sid, idle_event(&sid));
            }
            ("die", _) if !sh.lock().unwrap().log.parent().unwrap().join("opencode-died").exists() => {
                std::fs::write(sh.lock().unwrap().log.parent().unwrap().join("opencode-died"), "x").unwrap();
                emit(&sh, &sid, assistant);
                emit(&sh, &sid, upd(tpart(&sid, &mid, &part_id("t"), "about to die")));
                pause(300).await;
                eprintln!("fatal: kaboom-from-fake");
                std::process::exit(1);
            }
            ("drop", 1) => {
                emit(&sh, &sid, assistant);
                emit(&sh, &sid, upd(tpart(&sid, &mid, &part_id("t"), "part one ")));
                pause(200).await;
                let full = tpart(&sid, &mid, &part_id("t"), "part one part two");
                let mut st = sh.lock().unwrap();
                st.busy.remove(&sid);
                st.messages.entry(sid.clone()).or_default().push(assistant_record(&sid, &mid, &provider, &model, vec![full]));
                for (tx, _) in st.subs.drain(..) {
                    let _ = tx.send(None);
                }
            }
            ("text", _) => {
                emit(&sh, &sid, assistant);
                let reasoning = rpart(&sid, &mid, &part_id("r"), "thinking hard");
                emit(&sh, &sid, upd(reasoning.clone()));
                let tid = part_id("t");
                for shown in ["He", "Hello"] {
                    emit(&sh, &sid, upd(tpart(&sid, &mid, &tid, shown)));
                }
                emit(&sh, &sid, ev("message.part.delta", json!({ "sessionID": sid, "messageID": mid, "partID": tid, "field": "text", "delta": " wor" })));
                let text_part = tpart(&sid, &mid, &tid, "Hello wor");
                emit(&sh, &sid, upd(text_part.clone()));
                emit(&sh, &sid, upd(text_part.clone()));
                let tool_id = part_id("c");
                emit(&sh, &sid, upd(toolpart(&sid, &mid, &tool_id, "call_1", "running", None, None)));
                let tool_done = toolpart(&sid, &mid, &tool_id, "call_1", "completed", Some("hi"), None);
                emit(&sh, &sid, upd(tool_done.clone()));
                let s1 = sfpart(&sid, &mid, &part_id("s1"), (100, 20, 5, 10, 0), Some(0.25));
                emit(&sh, &sid, upd(s1.clone()));
                emit(&sh, &sid, upd(s1.clone()));
                let s2 = sfpart(&sid, &mid, &part_id("s2"), (50, 10, 0, 0, 5), Some(0.125));
                emit(&sh, &sid, upd(s2.clone()));
                parts.extend([reasoning, text_part, tool_done, s1, s2]);
                finish(&sh, &sid, &mid, &provider, &model, parts).await;
            }
            ("no_cost", _) => {
                emit(&sh, &sid, assistant);
                let t = tpart(&sid, &mid, &part_id("t"), "free answer");
                emit(&sh, &sid, upd(t.clone()));
                let s = sfpart(&sid, &mid, &part_id("s"), (10, 5, 0, 0, 0), None);
                emit(&sh, &sid, upd(s.clone()));
                finish(&sh, &sid, &mid, &provider, &model, vec![t, s]).await;
            }
            ("permission", _) if text.contains("late") => {
                emit(&sh, &sid, assistant);
                let t = tpart(&sid, &mid, &part_id("t"), "quick");
                emit(&sh, &sid, upd(t.clone()));
                finish(&sh, &sid, &mid, &provider, &model, vec![t]).await;
                pause(300).await;
                emit(&sh, &sid, asked(&sid, &format!("per_late_{sid}"), "bash", &["echo late"], Some("echo late")));
            }
            ("permission" | "legacy_reply" | "reply_fails", _) => {
                emit(&sh, &sid, assistant);
                let tool_id = part_id("c");
                emit(&sh, &sid, upd(toolpart(&sid, &mid, &tool_id, "call_p", "running", None, None)));
                let perm = format!("per_{sid}_{n}");
                emit(&sh, &sid, asked(&sid, &perm, "bash", &["echo hi"], Some("echo hi")));
                let (tool, said) = match wait_reply(&sh, &sid, &perm, Duration::from_secs(15)).await.as_deref() {
                    Some("once") => (toolpart(&sid, &mid, &tool_id, "call_p", "completed", Some("hi"), None), "ran it"),
                    Some(_) => (toolpart(&sid, &mid, &tool_id, "call_p", "error", None, Some("The user rejected permission")), "skipped it"),
                    None => return,
                };
                emit(&sh, &sid, upd(tool.clone()));
                let t = tpart(&sid, &mid, &part_id("t"), said);
                emit(&sh, &sid, upd(t.clone()));
                finish(&sh, &sid, &mid, &provider, &model, vec![tool, t]).await;
            }
            ("permission_secret", _) => {
                emit(&sh, &sid, assistant);
                let asks: [(&str, &str, Option<&str>); 3] = [
                    ("bash", "cat ~/.local/share/opencode/auth.json", Some("cat ~/.local/share/opencode/auth.json")),
                    ("external_directory", "/etc/*", None),
                    ("bash", "echo $PASEO_PASSWORD", Some("echo $PASEO_PASSWORD")),
                ];
                for (i, (permission, pattern, command)) in asks.iter().enumerate() {
                    let perm = format!("per_{sid}_s{i}");
                    emit(&sh, &sid, asked(&sid, &perm, permission, &[*pattern], *command));
                    wait_reply(&sh, &sid, &perm, Duration::from_secs(5)).await;
                }
                let t = tpart(&sid, &mid, &part_id("t"), "done");
                emit(&sh, &sid, upd(t.clone()));
                finish(&sh, &sid, &mid, &provider, &model, vec![t]).await;
            }
            ("foreign_session", _) => {
                emit(&sh, &sid, assistant);
                let f = "ses_foreign";
                sh.lock().unwrap().sessions.insert(f.to_string(), "/foreign/dir".into());
                emit(&sh, f, busy_event(f));
                emit(&sh, f, ev("message.updated", json!({ "info": { "id": "msg_f1", "sessionID": f, "role": "assistant", "providerID": "fakeprov", "modelID": "fake-model" } })));
                emit(&sh, f, upd(tpart(f, "msg_f1", "prt_f1", "FOREIGN-TEXT")));
                emit(&sh, f, asked(f, "per_foreign", "bash", &["echo foreign"], Some("echo foreign")));
                emit(&sh, f, upd(sfpart(f, "msg_f1", "prt_f2", (999_999, 999_999, 0, 0, 0), Some(99.0))));
                emit(&sh, f, idle_event(f));
                emit_in(&sh, Some("/not/the/agent/dir"), &sid, upd(tpart(&sid, &mid, "prt_wrong", "WRONG-DIR-TEXT")));
                let t = tpart(&sid, &mid, &part_id("t"), "own answer");
                emit(&sh, &sid, upd(t.clone()));
                let s = sfpart(&sid, &mid, &part_id("s"), (7, 3, 0, 0, 0), Some(0.01));
                emit(&sh, &sid, upd(s.clone()));
                finish(&sh, &sid, &mid, &provider, &model, vec![t, s]).await;
            }
            _ => {
                if scenario == "two_sessions" {
                    wait_for(|| sh.lock().unwrap().busy.len() >= 2, 10_000).await;
                    pause(100).await;
                }
                emit(&sh, &sid, assistant);
                let t = tpart(&sid, &mid, &part_id("t"), &format!("reply-to:{text}"));
                emit(&sh, &sid, upd(t.clone()));
                finish(&sh, &sid, &mid, &provider, &model, vec![t]).await;
            }
        }
    }

    // ------------------------------------------------------------------
    // Test-side helpers
    // ------------------------------------------------------------------

    /// `dir/fake-opencode-<scenario>.sh`, or a launcher in front of it that keeps
    /// running while the server is its child (like the npm shim), so the group
    /// kill has to reach past the leader.
    fn fake_opencode(dir: &Path, scenario: &str, launcher: bool) -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let inner = dir.join(format!("fake-opencode-{scenario}.sh"));
        let script = r#"#!/bin/sh
D='@DIR@'
st() { p=$(cat "$D/$1" 2>/dev/null); if [ -n "$p" ] && [ -r "/proc/$p/stat" ] && ! grep -q ') Z' "/proc/$p/stat"; then echo alive; else echo gone; fi; }
echo "$$ $*" >> "$D/opencode-spawns"
echo "opencode: claude=$(st claude-pid) codex=$(st codex-pid)" >> "$D/saw"
echo $$ > "$D/opencode-pid"
echo $$ >> "$D/opencode-pids"
ps -o pgid= -p $$ | tr -d ' ' > "$D/opencode-pgid"
/usr/bin/env > "$D/opencode-env"
printf '%s' "$OPENCODE_CONFIG_CONTENT" > "$D/opencode-config"
awk '{print $19}' /proc/$$/stat > "$D/opencode-nice"
cat /proc/$$/oom_score_adj > "$D/opencode-oom"
grep 'Max file size' /proc/$$/limits > "$D/opencode-fsize"
pwd -P > "$D/opencode-cwd"
FAKE_OPENCODE_ARGS="$*" FAKE_OPENCODE_SCENARIO='@SCENARIO@' FAKE_OPENCODE_LOG="$D/opencode-requests" exec '@EXE@' --exact fake_opencode_server --ignored --nocapture
"#
        .replace("@DIR@", &dir.display().to_string())
        .replace("@SCENARIO@", scenario)
        .replace("@EXE@", &exe.display().to_string());
        write_script(&inner, &script);
        if !launcher {
            return inner;
        }
        let outer = dir.join(format!("fake-opencode-{scenario}-launcher.sh"));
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

    fn start_opencode(dir: PathBuf, scenario: &str, launcher: bool, extra: &[(&str, &str)]) -> Daemon {
        let bin = fake_opencode(&dir, scenario, launcher);
        for sub in ["userhome", "xdg-config", "xdg-data", "xdg-run"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::set_permissions(dir.join("xdg-run"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let defaults: Vec<(&str, String)> = vec![
            ("PASEO_OPENCODE_BIN", bin.display().to_string()),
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
        reap_opencode_children(&d.dir);
        let dir = d.dir.clone();
        std::mem::forget(d);
        dir
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    fn requests(dir: &Path) -> Vec<Value> {
        read(dir, "opencode-requests").lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    fn hits(dir: &Path, method: &str, path: &str) -> Vec<Value> {
        requests(dir).into_iter().filter(|r| r["method"] == method && r["path"] == path).collect()
    }

    fn prompt_bodies(dir: &Path) -> Vec<Value> {
        requests(dir).into_iter().filter(|r| r["method"] == "POST" && r["path"].as_str().is_some_and(|p| p.ends_with("/prompt_async"))).map(|r| r["body"].clone()).collect()
    }

    fn truncate_requests(dir: &Path) {
        std::fs::write(dir.join("opencode-requests"), "").unwrap();
    }

    fn spawn_count(dir: &Path) -> usize {
        read(dir, "opencode-spawns").lines().count()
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

    async fn new_agent_with(ws: &mut Ws, cwd: &Path, mode: &str, model: &str, prompt: &str) -> String {
        std::fs::create_dir_all(cwd).unwrap();
        let config = json!({ "provider": "opencode", "cwd": cwd.to_string_lossy(), "modeId": mode, "model": model });
        send(ws, session(json!({ "type": "create_agent_request", "requestId": "oc-create", "config": config, "initialPrompt": prompt }))).await;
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
        rpc(ws, json!({ "type": "send_agent_message_request", "requestId": "oc-say", "agentId": agent, "text": text }), "send_agent_message_response").await
    }

    async fn cancel(ws: &mut Ws, agent: &str) -> Value {
        rpc(ws, json!({ "type": "cancel_agent_request", "requestId": "oc-cancel", "agentId": agent }), "cancel_agent_response").await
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

    fn oc_config(cwd: &Path, mode: &str) -> Value {
        std::fs::create_dir_all(cwd).unwrap();
        json!({ "provider": "opencode", "cwd": cwd.to_string_lossy(), "modeId": mode, "model": MODEL })
    }

    async fn timeline(ws: &mut Ws, agent: &str) -> Vec<Value> {
        let p = rpc(ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "oc-tl", "agentId": agent, "direction": "tail", "limit": 200 }), "fetch_agent_timeline_response").await;
        p["entries"].as_array().cloned().unwrap_or_default().into_iter().map(|e| e["item"].clone()).collect()
    }

    fn assistant_text(items: &[Value]) -> String {
        items.iter().filter(|i| i["type"] == "assistant_message").filter_map(|i| i["text"].as_str()).collect()
    }

    async fn usage_cards(ws: &mut Ws) -> Vec<Value> {
        send(ws, session(json!({ "type": "usage.list_reports.request", "requestId": "oc-u" }))).await;
        let mut reports = Vec::new();
        loop {
            let m = recv_until(ws, |v| {
                let t = v["message"]["type"].as_str().unwrap_or("");
                (t.starts_with("usage.list_reports.") && v["message"]["payload"]["requestId"] == "oc-u").then(|| v["message"].clone())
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

    fn agent_record(dir: &Path, id: &str) -> Value {
        let all: Value = serde_json::from_slice(&std::fs::read(dir.join("home").join("agents.json")).unwrap()).unwrap();
        all.as_array().unwrap().iter().find(|a| a["id"] == id).cloned().unwrap_or(Value::Null)
    }

    fn edit_agent_record(dir: &Path, id: &str, edit: impl FnOnce(&mut Value)) {
        let file = dir.join("home").join("agents.json");
        let mut all: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let rec = all.as_array_mut().unwrap().iter_mut().find(|a| a["id"] == id).expect("agent record");
        edit(rec);
        std::fs::write(&file, serde_json::to_vec(&all).unwrap()).unwrap();
    }

    fn mcp_tool(d: &Daemon, name: &str) -> Value {
        let r = mcp_call(d, "tools/call", json!({ "name": name, "arguments": {} }));
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    fn signal(pid: i32, sig: i32) {
        unsafe { libc::kill(pid, sig) };
    }

    /// Frames that carry a permission prompt for the agent.
    fn permission_requests(frames: &[Value], agent: &str) -> Vec<Value> {
        frames.iter().filter(|m| m["type"] == "agent_permission_request" && m["payload"]["agentId"] == agent).map(|m| m["payload"]["request"].clone()).collect()
    }

    async fn wait_for_permission(ws: &mut Ws, agent: &str) -> Value {
        recv_until(ws, |v| (v["message"]["type"] == "agent_permission_request" && v["message"]["payload"]["agentId"] == agent).then(|| v["message"]["payload"]["request"].clone())).await
    }

    async fn answer_permission(ws: &mut Ws, agent: &str, request_id: &str, behavior: &str) {
        send(ws, session(json!({ "type": "agent_permission_response", "requestId": request_id, "agentId": agent, "response": { "behavior": behavior } }))).await;
    }

    fn uid() -> u32 {
        unsafe { libc::getuid() }
    }

    // ------------------------------------------------------------------
    // Provider registration, spawn and lifecycle (AC 1-14)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn opencode_is_listed_with_its_modes() {
        let d = start("ocmodes", None);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let listed = rpc(&mut ws, json!({ "type": "list_available_providers_request", "requestId": "lp" }), "list_available_providers_response").await;
        let entry = listed["providers"].as_array().unwrap().iter().find(|p| p["provider"] == "opencode").cloned().expect("opencode is listed");
        assert_eq!(entry["available"], false, "{entry}");
        let modes = rpc(&mut ws, json!({ "type": "list_provider_modes_request", "requestId": "lm", "provider": "opencode" }), "list_provider_modes_response").await;
        let ids: Vec<&str> = modes["modes"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["build", "plan", "bypassPermissions"], "{modes}");
        drop(ws);
        drop(d);
        let d = start_opencode(unique_dir("ocmodes2"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let listed = rpc(&mut ws, json!({ "type": "list_available_providers_request", "requestId": "lp" }), "list_available_providers_response").await;
        let entry = listed["providers"].as_array().unwrap().iter().find(|p| p["provider"] == "opencode").cloned().unwrap();
        assert_eq!(entry["available"], true, "{entry}");
    }

    #[tokio::test]
    async fn opencode_spawns_the_configured_binary() {
        let d = start_opencode(unique_dir("ocspawn"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        let spawns = read(&d.dir, "opencode-spawns");
        assert_eq!(spawns.lines().count(), 1, "{spawns}");
        assert!(spawns.contains("serve --hostname 127.0.0.1 --port "), "{spawns}");
    }

    #[tokio::test]
    async fn opencode_missing_binary_fails_the_turn_and_claude_still_works() {
        let d = start("ocmissing", None);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("/nonexistent/opencode"), "{error}");
        assert!(error.contains("npm i -g opencode-ai"), "{error}");
        let claude = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": d.dir.join("work").to_string_lossy(), "modeId": "bypassPermissions" }), "still there?").await;
        assert!(!claude.is_empty());
    }

    #[tokio::test]
    async fn opencode_turn_streams_text_reasoning_tools_and_usage() {
        let d = start_opencode(unique_dir("ocstream"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        let agent = new_agent(&mut ws, &cwd, "build", "hi").await;
        let frames = turn_frames(&mut ws, &agent).await;
        let kinds = event_kinds(&stream_events(&frames, &agent));
        assert_eq!(kinds.iter().filter(|k| *k == "turn_started").count(), 1, "{kinds:?}");
        assert_eq!(kinds.last().unwrap(), "turn_completed", "{kinds:?}");
        assert_eq!(kinds.iter().filter(|k| *k == "turn_completed").count(), 1, "{kinds:?}");
        assert_eq!(spawn_count(&d.dir), 1);

        // Neutral directory: outside the state dir and the user's home, empty, 0700.
        let neutral = PathBuf::from(read(&d.dir, "opencode-cwd").trim());
        assert_eq!(neutral, std::fs::canonicalize(d.dir.join("xdg-run").join(format!("feiyi-opencode-{}", uid()))).unwrap());
        assert!(!neutral.starts_with(d.dir.join("home")) && !neutral.starts_with(d.dir.join("userhome")), "{neutral:?}");
        assert_eq!(std::fs::metadata(&neutral).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read_dir(&neutral).unwrap().count(), 0);

        // The prompt goes out only after `server.connected` was written, and every call authenticated.
        let log = requests(&d.dir);
        let connected = log.iter().find(|r| r["method"] == "SSE").expect("stream opened")["t"].as_u64().unwrap();
        let prompt_at = log.iter().find(|r| r["path"].as_str().is_some_and(|p| p.ends_with("/prompt_async"))).unwrap()["t"].as_u64().unwrap();
        assert!(prompt_at >= connected, "prompt at {prompt_at} before server.connected at {connected}");
        let (open, authed): (Vec<&Value>, Vec<&Value>) = log.iter().filter(|r| r["method"] != "SSE").partition(|r| r["auth"] == false);
        assert!(matches!(open.as_slice(), [r] if r["method"] == "GET" && r["path"] == "/session" && r["authOk"] == false), "only the password check goes without it: {open:?}");
        assert!(authed.iter().all(|r| r["authOk"] == true), "{log:?}");
        let body = &prompt_bodies(&d.dir)[0];
        assert_eq!(body["agent"], "build", "{body}");
        assert_eq!(body["model"], json!({ "providerID": "fakeprov", "modelID": "fake-model" }), "{body}");
        assert_eq!(body["parts"], json!([{ "type": "text", "text": "hi" }]), "{body}");

        let items = timeline(&mut ws, &agent).await;
        assert_eq!(assistant_text(&items), "Hello wor", "{items:?}");
        assert!(items.iter().any(|i| i["type"] == "reasoning" && i["text"].as_str().unwrap_or("").contains("thinking hard")), "{items:?}");
        let tools: Vec<&Value> = items.iter().filter(|i| i["type"] == "tool_call").collect();
        assert_eq!(tools.len(), 1, "{items:?}");
        assert_eq!((tools[0]["callId"].as_str(), tools[0]["status"].as_str()), (Some("call_1"), Some("completed")));

        let cards = usage_cards(&mut ws).await;
        let card = cards.iter().find(|c| c["id"] == "opencode:fakeprov/fake-model").unwrap_or_else(|| panic!("no model card in {cards:?}"));
        assert_eq!(balance(card, "tokens-all"), 200, "{card}");
        assert_eq!(balance(card, "cost-all").as_f64(), Some(0.375), "{card}");
        assert!(!card.to_string().contains("no cost reported"), "{card}");
    }

    #[tokio::test]
    async fn opencode_two_projects_share_one_server_with_their_own_directories() {
        let d = start_opencode(unique_dir("octwo"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (a, b) = (d.dir.join("proj-a"), d.dir.join("proj-b"));
        chat(&mut ws, &a, "build", "one").await;
        chat(&mut ws, &b, "build", "two").await;
        assert_eq!(spawn_count(&d.dir), 1);
        let log = requests(&d.dir);
        let session_calls: Vec<&Value> = log.iter().filter(|r| r["path"].as_str().is_some_and(|p| p.starts_with("/session"))).collect();
        for r in &session_calls {
            assert_eq!(r["directory"], r["headerDirectory"], "{r}");
        }
        let dir_of = |sid: &str| {
            log.iter().find(|r| r["path"] == format!("/session/{sid}/prompt_async")).map(|r| r["directory"].as_str().unwrap().to_string()).unwrap()
        };
        assert_eq!(dir_of("ses_1"), std::fs::canonicalize(&a).unwrap().to_string_lossy());
        assert_eq!(dir_of("ses_2"), std::fs::canonicalize(&b).unwrap().to_string_lossy());
    }

    #[tokio::test]
    async fn opencode_fixed_port_is_used() {
        let port = free_port();
        let d = start_opencode(unique_dir("ocport"), "text", false, &[("PASEO_OPENCODE_PORT", &port.to_string())]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert!(read(&d.dir, "opencode-spawns").contains(&format!("--port {port}")));
    }

    #[tokio::test]
    async fn opencode_busy_fixed_port_fails_naming_it() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let d = start_opencode(unique_dir("ocbusy"), "text", false, &[("PASEO_OPENCODE_PORT", &port.to_string())]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains(&port.to_string()) && error.contains("PASEO_OPENCODE_PORT"), "{error}");
        assert_eq!(spawn_count(&d.dir), 0, "no spawn and no other port");
    }

    #[tokio::test]
    async fn opencode_port_race_retries_then_gives_up() {
        // Keep-warm off: its own warm-up would add a second round of spawns once the tick finds the server down.
        let d = start_opencode(unique_dir("ocrace"), "inuse_always", false, &[("PASEO_OPENCODE_KEEP_WARM", "false")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("in use"), "{end}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(spawn_count(&d.dir), 3, "three attempts, never a fourth");
    }

    #[tokio::test]
    async fn opencode_port_race_once_recovers() {
        let d = start_opencode(unique_dir("ocrace1"), "inuse_once", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert_eq!(spawn_count(&d.dir), 2);
    }

    #[tokio::test]
    async fn opencode_exit_before_ready_reports_stderr_and_next_turn_restarts() {
        let d = start_opencode(unique_dir("ocexit"), "exit_once", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("missing-thing-xyz"), "{error}");
        assert!(error.len() < 4096, "stderr is clipped: {}", error.len());
        assert_eq!(say(&mut ws, &agent, "again").await["accepted"], true);
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(spawn_count(&d.dir), 2);
    }

    #[tokio::test]
    async fn opencode_child_gets_agent_priority() {
        let d = start_opencode(unique_dir("ocprio"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(read(&d.dir, "opencode-nice").trim(), "10");
        let daemon_oom: i32 = std::fs::read_to_string(format!("/proc/{}/oom_score_adj", d.child.id())).unwrap().trim().parse().unwrap();
        let child_oom: i32 = read(&d.dir, "opencode-oom").trim().parse().unwrap();
        assert_eq!(child_oom, (daemon_oom + 500).min(1000));
        let limit = read(&d.dir, "opencode-fsize");
        assert!(limit.contains("2147483648") && !limit.contains("unlimited"), "{limit}");
    }

    #[tokio::test]
    async fn opencode_idle_child_is_stopped_and_idle_zero_keeps_it() {
        let idle = [("PASEO_OPENCODE_KEEP_WARM", "false"), ("PASEO_OPENCODE_IDLE_SECS", "1")];
        let d = start_opencode(unique_dir("ocidle"), "text", false, &idle);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let pid = pid_in(&d.dir, "opencode-pid").unwrap();
        wait_until("idle server stopped", || !alive(pid)).await;
        drop(ws);
        drop(d);

        let never = [("PASEO_OPENCODE_KEEP_WARM", "false"), ("PASEO_OPENCODE_IDLE_SECS", "0")];
        let d = start_opencode(unique_dir("ocidle0"), "text", false, &never);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(alive(pid_in(&d.dir, "opencode-pid").unwrap()), "idle 0 means never reap");
        drop(ws);
        drop(d);

        let d = start_opencode(unique_dir("ocidlebusy"), "hang", false, &idle);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        new_agent(&mut ws, &d.dir.join("work"), "build", "hi").await;
        wait_until("prompt sent", || !prompt_bodies(&d.dir).is_empty()).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(alive(pid_in(&d.dir, "opencode-pid").unwrap()), "a running turn keeps the server");
    }

    // ------------------------------------------------------------------
    // One-CLI queue and process groups (AC 15-18, 51)
    // ------------------------------------------------------------------

    fn wrappers(dir: &Path) -> (PathBuf, PathBuf) {
        let claude = recording_wrapper(dir, "claude", &["opencode", "codex"], &fake_claude(dir, "ok"));
        let codex = recording_wrapper(dir, "codex", &["claude", "opencode"], &fake_codex(dir));
        (claude, codex)
    }

    #[tokio::test]
    async fn opencode_takes_its_turn_in_the_one_cli_queue() {
        let dir = unique_dir("ocqueue");
        let (claude, codex) = wrappers(&dir);
        let env = [("PASEO_CLAUDE_BIN", claude.to_str().unwrap()), ("PASEO_CODEX_BIN", codex.to_str().unwrap())];
        let d = start_opencode(dir, "text", false, &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "first").await;
        let jobs = [
            ("job-oc", oc_config(&cwd, "build"), "second"),
            ("job-codex", json!({ "provider": "codex", "cwd": cwd.to_string_lossy(), "modeId": "full-access" }), "third"),
        ];
        let done = run_many(&mut ws, &jobs).await;
        let order: Vec<&str> = done.iter().map(|(l, _, _)| l.as_str()).collect();
        assert_eq!(order, ["job-oc", "job-codex"], "FIFO: {done:?}");
        assert!(done.iter().all(|(_, _, e)| e["type"] == "turn_completed"), "{done:?}");
        let saw = read(&d.dir, "saw");
        for line in saw.lines() {
            assert!(!line.contains("=alive"), "two CLIs had a process at once: {saw}");
        }
        assert_eq!(saw.lines().count(), 3, "{saw}");
    }

    #[tokio::test]
    async fn opencode_group_is_gone_before_the_next_cli_starts() {
        let dir = unique_dir("ocgone");
        let (claude, codex) = wrappers(&dir);
        let env = [("PASEO_CLAUDE_BIN", claude.to_str().unwrap()), ("PASEO_CODEX_BIN", codex.to_str().unwrap())];
        let d = start_opencode(dir, "text", false, &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        chat(&mut ws, &cwd, "build", "hi").await;
        let pgid = pid_in(&d.dir, "opencode-pgid").unwrap();
        assert!(group_members(pgid).len() >= 2, "leader and grandchild run");
        create_agent_with(&mut ws, json!({ "provider": "codex", "cwd": cwd.to_string_lossy(), "modeId": "full-access" }), "next").await;
        assert!(read(&d.dir, "saw").contains("codex: claude=gone opencode=gone"), "{}", read(&d.dir, "saw"));
        assert!(group_members(pgid).is_empty(), "{:?}", group_members(pgid));
    }

    /// The leader ignores SIGTERM for a second, so the group is still dying when the next turn is queued.
    async fn slow_term_hands_over(provider: &str, mode: &str, expect: &str) {
        let dir = unique_dir(&format!("ocslow{provider}"));
        let (claude, codex) = wrappers(&dir);
        let bins = [("PASEO_CLAUDE_BIN", claude.to_str().unwrap()), ("PASEO_CODEX_BIN", codex.to_str().unwrap())];
        let d = start_opencode(dir, "slow_term", false, &bins);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        chat(&mut ws, &cwd, "build", "hi").await;
        create_agent_with(&mut ws, json!({ "provider": provider, "cwd": cwd.to_string_lossy(), "modeId": mode }), "next").await;
        assert!(read(&d.dir, "saw").contains(expect), "{}", read(&d.dir, "saw"));
    }

    #[tokio::test]
    async fn opencode_slow_to_die_holds_claude_back() {
        slow_term_hands_over("claude", "bypassPermissions", "claude: opencode=gone codex=gone").await;
    }

    #[tokio::test]
    async fn opencode_slow_to_die_holds_codex_back() {
        slow_term_hands_over("codex", "full-access", "codex: claude=gone opencode=gone").await;
    }

    /// B-1: the switch and the slow stop happen in one queue pass; the new CLI still waits for the group.
    #[tokio::test]
    async fn opencode_switch_waits_for_a_slow_stop() {
        let dir = unique_dir("ocslowterm");
        let (claude, codex) = wrappers(&dir);
        let bins = [("PASEO_CLAUDE_BIN", claude.to_str().unwrap()), ("PASEO_CODEX_BIN", codex.to_str().unwrap())];
        let d = start_opencode(dir, "slow_term", false, &bins);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        chat(&mut ws, &cwd, "build", "hi").await;
        create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "now claude").await;
        let saw = read(&d.dir, "saw");
        assert!(saw.contains("claude: opencode=gone"), "Claude started while the slow OpenCode group was still dying: {saw}");
    }

    async fn group_dies(how: &str, launcher: bool) {
        let idle = [("PASEO_OPENCODE_KEEP_WARM", "false"), ("PASEO_OPENCODE_IDLE_SECS", "1")];
        let extra: &[(&str, &str)] = if how == "idle" { &idle } else { &[] };
        let d = start_opencode(unique_dir(&format!("ocgrp{how}")), "text", launcher, extra);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        chat(&mut ws, &cwd, "build", "hi").await;
        let pgid = pid_in(&d.dir, "opencode-pgid").unwrap();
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
    async fn opencode_group_dies_on_idle_reap() {
        group_dies("idle", false).await;
    }
    #[tokio::test]
    async fn opencode_group_dies_on_idle_reap_behind_a_launcher() {
        group_dies("idle", true).await;
    }
    #[tokio::test]
    async fn opencode_group_dies_on_switch_to_claude() {
        group_dies("switch", false).await;
    }
    #[tokio::test]
    async fn opencode_group_dies_on_switch_to_claude_behind_a_launcher() {
        group_dies("switch", true).await;
    }
    #[tokio::test]
    async fn opencode_group_dies_on_daemon_shutdown() {
        group_dies("shutdown", false).await;
    }
    #[tokio::test]
    async fn opencode_group_dies_on_daemon_shutdown_behind_a_launcher() {
        group_dies("shutdown", true).await;
    }

    #[tokio::test]
    async fn opencode_stale_pid_file_is_swept_at_start() {
        struct KillGroup(i32);
        impl Drop for KillGroup {
            fn drop(&mut self) {
                unsafe { libc::killpg(self.0, libc::SIGKILL) };
            }
        }
        // A pid file naming something that is not `opencode serve` is left alone.
        let dir = unique_dir("ocstale1");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let mut bystander = std::process::Command::new("sleep").arg("600").process_group(0).spawn().unwrap();
        let _guard = KillGroup(bystander.id() as i32);
        std::fs::write(dir.join("home").join(OPENCODE_PID_FILE), format!("{} {}\n", bystander.id(), start_time_of(bystander.id()))).unwrap();
        let d = start_opencode(dir, "text", false, &[]);
        assert!(bystander.try_wait().unwrap().is_none(), "an unrelated process was killed");
        drop(d);

        // A leftover `opencode serve` and its child are killed, and nothing attaches to it.
        let dir = unique_dir("ocstale2");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("stale")).unwrap();
        let stale = dir.join("stale").join("opencode");
        write_script(&stale, &format!("#!/bin/sh\nsleep 600 &\necho $! > '{}'\nwait\n", dir.join("stale-grandchild").display()));
        let mut leader = std::process::Command::new(&stale).args(["serve", "--port", "1"]).process_group(0).spawn().unwrap();
        let _guard = KillGroup(leader.id() as i32);
        wait_until("stale child started", || pid_in(&dir, "stale-grandchild").is_some()).await;
        let grandchild = pid_in(&dir, "stale-grandchild").unwrap();
        std::fs::write(dir.join("home").join(OPENCODE_PID_FILE), format!("{} {}\n", leader.id(), start_time_of(leader.id()))).unwrap();
        let d = start_opencode(dir, "text", false, &[]);
        wait_until("stale leader killed", || leader.try_wait().unwrap().is_some()).await;
        wait_until("stale child killed", || !alive(grandchild)).await;
        assert_eq!(spawn_count(&d.dir), 0);
        drop(d);

        // The same command line under another start time is a reused pid: left alone.
        let dir = unique_dir("ocstale3");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("stale")).unwrap();
        let stale = dir.join("stale").join("opencode");
        write_script(&stale, "#!/bin/sh\nsleep 600 &\nwait\n");
        let mut reused = std::process::Command::new(&stale).args(["serve", "--port", "1"]).process_group(0).spawn().unwrap();
        let _guard = KillGroup(reused.id() as i32);
        std::fs::write(dir.join("home").join(OPENCODE_PID_FILE), format!("{} {}\n", reused.id(), start_time_of(reused.id()) + 1)).unwrap();
        let d = start_opencode(dir, "text", false, &[]);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(reused.try_wait().unwrap().is_none(), "a process with another start time was killed");
        drop(d);
    }

    /// Field 22 of `/proc/<pid>/stat`.
    fn start_time_of(pid: u32) -> u64 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        stat.rsplit(") ").next().unwrap().split_whitespace().nth(19).unwrap().parse().unwrap()
    }

    #[tokio::test]
    async fn opencode_output_over_64_kib_does_not_block_the_child() {
        let d = start_opencode(unique_dir("ocnoisy"), "noisy", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        wait_until("the child finished writing 256 KiB to each pipe", || d.dir.join("opencode-noise-done").exists()).await;
    }

    #[tokio::test]
    async fn opencode_model_list_never_starts_the_server_while_another_cli_is_active() {
        let dir = unique_dir("oclistclaude");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let cached = json!([{ "provider": "opencode", "id": "cached/model", "label": "Cached / Model", "description": "Cached", "isDefault": true }]);
        std::fs::write(dir.join("home").join("opencode-models.json"), cached.to_string()).unwrap();
        let d = start_opencode(dir, "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": d.dir.to_string_lossy(), "modeId": "bypassPermissions" }), "claude holds the machine").await;
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "opencode" }), "list_provider_models_response").await;
        let ids: Vec<&str> = listed["models"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["cached/model"], "{listed}");
        assert_eq!(spawn_count(&d.dir), 0);
    }

    #[tokio::test]
    async fn opencode_model_list_note_text_when_no_cache_and_not_active() {
        let d = start_opencode(unique_dir("oclistnote"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "opencode" }), "list_provider_models_response").await;
        assert_eq!(listed["models"], json!([]), "{listed}");
        assert_eq!(listed["error"], "Start an OpenCode chat to load models", "{listed}");
        assert_eq!(spawn_count(&d.dir), 0);
    }

    #[tokio::test]
    async fn opencode_max_active_one_queues_the_second_turn() {
        let d = start_opencode(unique_dir("ocmax"), "hang", false, &[("PASEO_OPENCODE_MAX_ACTIVE", "1")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let first = new_agent(&mut ws, &d.dir.join("a"), "build", "one").await;
        wait_until("first prompt", || prompt_bodies(&d.dir).len() == 1).await;
        let second = new_agent(&mut ws, &d.dir.join("b"), "build", "two").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(prompt_bodies(&d.dir).len(), 1, "the second turn waits for a slot");
        cancel(&mut ws, &first).await;
        wait_until("second prompt after the first ended", || prompt_bodies(&d.dir).len() == 2).await;
        cancel(&mut ws, &second).await;
    }

    // ------------------------------------------------------------------
    // Models and modes (AC 19-24)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn opencode_model_cache_survives_restart_and_corrupt_file_is_rebuilt() {
        let d = start_opencode(unique_dir("occache"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let cache = d.dir.join("home").join("opencode-models.json");
        wait_until("cache written", || cache.exists()).await;
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "opencode" }), "list_provider_models_response").await;
        let models = listed["models"].as_array().unwrap();
        let mut ids: Vec<&str> = models.iter().map(|m| m["id"].as_str().unwrap()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["apiprov/api-model", "fakeprov/fake-model", "fakeprov/other-model", "openrouter/anthropic/claude-x"], "connected or api source only: {listed}");
        assert_eq!(models.iter().filter(|m| m["isDefault"] == true).count(), 1);
        let fake = models.iter().find(|m| m["id"] == MODEL).unwrap();
        assert_eq!(fake["label"], "Fake Provider / Fake Model");
        assert_eq!(fake["isDefault"], true);
        let dir = stop_keep(d);

        // Restart with no OpenCode binary: nothing is active, so the list comes from disk.
        let d = start_with(dir, None, "ok", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "opencode" }), "list_provider_models_response").await;
        assert_eq!(listed["models"].as_array().unwrap().len(), 4, "{listed}");
        let dir = stop_keep(d);

        // A corrupt file is ignored and rebuilt. OpenCode is still the last-used CLI, so listing may start the server.
        std::fs::write(dir.join("home").join("opencode-models.json"), "{not json").unwrap();
        let d = start_opencode(dir, "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "opencode" }), "list_provider_models_response").await;
        assert_eq!(listed["models"].as_array().unwrap().len(), 4, "{listed}");
        wait_until("cache rebuilt", || serde_json::from_str::<Value>(&read(&d.dir.join("home"), "opencode-models.json")).is_ok_and(|v| v.as_array().is_some_and(|a| a.len() == 4))).await;
    }

    /// Failure-mode table: the provider call fails. The turn fails and nothing is cached.
    #[tokio::test]
    async fn opencode_provider_list_error_fails_the_turn_and_writes_no_cache() {
        let d = start_opencode(unique_dir("ocprovfail"), "provider_error", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(prompt_bodies(&d.dir).is_empty(), "no prompt without a resolved model");
        assert!(!hits(&d.dir, "GET", "/provider").is_empty(), "the list was asked for");
        assert!(!d.dir.join("home").join("opencode-models.json").exists(), "a failed fetch writes no cache");
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "opencode" }), "list_provider_models_response").await;
        assert_eq!(listed["models"], json!([]), "{listed}");
    }

    #[tokio::test]
    async fn opencode_no_provider_connected_fails_with_auth_login_text() {
        let d = start_opencode(unique_dir("ocnoprov"), "no_provider", false, &[("PASEO_RETRY_MAX", "2"), ("PASEO_RETRY_BASE_SECS", "1")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let frames = turn_frames(&mut ws, &agent).await;
        let events = stream_events(&frames, &agent);
        let end = events.last().unwrap();
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("opencode auth login"), "{end}");
        let later = drain_for(&mut ws, 4000).await;
        let again = event_kinds(&stream_events(&later, &agent)).iter().filter(|k| *k == "turn_started").count();
        assert_eq!(again, 0, "a missing login is not retried");
        assert!(prompt_bodies(&d.dir).is_empty());
    }

    #[tokio::test]
    async fn opencode_unknown_or_slashless_model_fails_before_prompt_async() {
        let d = start_opencode(unique_dir("ocbadmodel"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        for (i, bad) in ["fakeprov/nonexistent", "justaname"].into_iter().enumerate() {
            let agent = new_agent_with(&mut ws, &d.dir.join(format!("w{i}")), "build", bad, "hi").await;
            let end = end_of_turn(&mut ws, &agent).await;
            assert_eq!(end["type"], "turn_failed", "{end}");
            let error = end["error"].as_str().unwrap();
            assert!(error.contains(bad), "{error}");
            assert!(error.to_ascii_lowercase().contains("pick another model"), "{error}");
        }
        assert!(prompt_bodies(&d.dir).is_empty());
    }

    #[tokio::test]
    async fn opencode_model_with_a_slash_in_its_id_is_split_on_the_first_slash() {
        let d = start_opencode(unique_dir("ocsplit"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent_with(&mut ws, &d.dir.join("work"), "build", "openrouter/anthropic/claude-x", "hi").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(prompt_bodies(&d.dir)[0]["model"], json!({ "providerID": "openrouter", "modelID": "anthropic/claude-x" }));
    }

    #[tokio::test]
    async fn opencode_modes_send_agent_and_bypass_allows_without_a_prompt() {
        let d = start_opencode(unique_dir("ocmodes3"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        for (i, mode) in ["build", "plan", "bypassPermissions"].into_iter().enumerate() {
            chat(&mut ws, &d.dir.join(format!("w{i}")), mode, "hi").await;
        }
        let agents: Vec<String> = prompt_bodies(&d.dir).iter().map(|b| b["agent"].as_str().unwrap().to_string()).collect();
        assert_eq!(agents, ["build", "plan", "build"]);
        drop(ws);
        drop(d);

        let d = start_opencode(unique_dir("ocbypass"), "permission", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "bypassPermissions", "plain").await;
        let frames = turn_frames(&mut ws, &agent).await;
        assert_eq!(stream_events(&frames, &agent).last().unwrap()["type"], "turn_completed");
        assert!(permission_requests(&frames, &agent).is_empty(), "bypass shows no prompt");
        let replies = hits(&d.dir, "POST", &format!("/permission/per_ses_1_1/reply"));
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["body"]["reply"], "once");
    }

    // ------------------------------------------------------------------
    // Sessions and turns (AC 25-35)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn opencode_new_agent_creates_a_session_in_its_directory() {
        let d = start_opencode(unique_dir("ocsess"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        let (agent, _) = chat(&mut ws, &cwd, "build", "hi").await;
        let created = hits(&d.dir, "POST", "/session");
        assert_eq!(created.len(), 1);
        assert_eq!(created[0]["directory"].as_str().unwrap(), std::fs::canonicalize(&cwd).unwrap().to_string_lossy());
        wait_until("session saved", || agent_record(&d.dir, &agent)["sessionId"] == "ses_1").await;
        say(&mut ws, &agent, "again").await;
        end_of_turn(&mut ws, &agent).await;
        assert_eq!(hits(&d.dir, "POST", "/session").len(), 1, "the second message resumes");
        assert!(hits(&d.dir, "GET", "/session/ses_1").len() <= 1, "checked once per generation");
    }

    #[tokio::test]
    async fn opencode_resumes_a_stored_session_and_reports_a_missing_one() {
        let d = start_opencode(unique_dir("ocresume"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        wait_until("session saved", || agent_record(&d.dir, &agent)["sessionId"] == "ses_1").await;
        let dir = stop_keep(d);
        truncate_requests(&dir);

        let d = start_opencode(dir, "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        say(&mut ws, &agent, "resume me").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert!(hits(&d.dir, "POST", "/session").is_empty());
        assert_eq!(hits(&d.dir, "POST", "/session/ses_1/prompt_async").len(), 1);
        let dir = stop_keep(d);
        truncate_requests(&dir);

        let d = start_opencode(dir, "gone", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        say(&mut ws, &agent, "where did it go").await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("ses_1") && error.contains("not found"), "{error}");
        assert_eq!(agent_record(&d.dir, &agent)["sessionId"], "ses_1", "the stored id is kept");
        assert!(hits(&d.dir, "POST", "/session").is_empty(), "no silent new session");
    }

    #[tokio::test]
    async fn opencode_resume_with_a_different_session_directory_fails() {
        let d = start_opencode(unique_dir("ocwrongdir"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        wait_until("session saved", || agent_record(&d.dir, &agent)["sessionId"] == "ses_1").await;
        let dir = stop_keep(d);
        truncate_requests(&dir);
        let d = start_opencode(dir, "wrong_dir", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        say(&mut ws, &agent, "hello").await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("/elsewhere/other-project") && error.contains("work"), "names both directories: {error}");
        assert!(prompt_bodies(&d.dir).is_empty(), "nothing was sent");
    }

    #[tokio::test]
    async fn opencode_hostile_ids_are_rejected_before_any_request() {
        let d = start_opencode(unique_dir("ochostile"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        wait_until("session saved", || agent_record(&d.dir, &agent)["sessionId"] == "ses_1").await;
        let mut dir = stop_keep(d);
        let long = "a".repeat(65);
        let cases: Vec<(&str, Value)> = vec![
            ("sessionId", json!("../x")),
            ("sessionId", json!("a%2fb")),
            ("sessionId", json!("a\u{0}b")),
            ("sessionId", json!(long)),
            ("cwd", json!("relative/dir")),
            ("cwd", json!("/tmp/with\u{0}nul")),
        ];
        for (field, value) in cases {
            edit_agent_record(&dir, &agent, |a| a[field] = value.clone());
            truncate_requests(&dir);
            let d = start_opencode(dir, "text", false, &[]);
            let mut ws = connect(d.port).await;
            hello(&mut ws, None).await;
            say(&mut ws, &agent, "hello").await;
            let end = end_of_turn(&mut ws, &agent).await;
            assert_eq!(end["type"], "turn_failed", "{field}={value}: {end}");
            assert!(!end["error"].as_str().unwrap().is_empty());
            let sessions: Vec<Value> = requests(&d.dir).into_iter().filter(|r| r["auth"] == true && r["path"].as_str().is_some_and(|p| p.starts_with("/session"))).collect();
            assert!(sessions.is_empty(), "{field}={value}: {sessions:?}");
            dir = stop_keep(d);
        }
    }

    #[tokio::test]
    async fn opencode_directory_with_unicode_spaces_hash_and_ampersand_arrives_intact() {
        let d = start_opencode(unique_dir("ocunicode"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        for name in ["caf\u{e9} dir", "\u{65e5}\u{672c}\u{8a9e}", "emoji-\u{1f600}", "a b#c&d"] {
            let cwd = d.dir.join(name);
            let (_, end) = chat(&mut ws, &cwd, "build", "hi").await;
            assert_eq!(end["type"], "turn_completed", "{name}: {end}");
            let want = std::fs::canonicalize(&cwd).unwrap().to_string_lossy().into_owned();
            let seen: Vec<Value> = requests(&d.dir).into_iter().filter(|r| r["directory"] == want.as_str()).collect();
            assert!(!seen.is_empty(), "{name}: no request carried {want}");
            for r in &seen {
                assert_eq!(r["headerDirectory"], want.as_str(), "{r}");
                assert!(!r["query"].as_str().unwrap().contains([' ', '#']), "raw query is encoded: {r}");
            }
        }
    }

    #[tokio::test]
    async fn opencode_directory_containing_a_percent_sequence_arrives_intact_or_is_refused() {
        let d = start_opencode(unique_dir("ocpercent"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("p%41%2Fq");
        let (_, end) = chat(&mut ws, &cwd, "build", "hi").await;
        let want = std::fs::canonicalize(&cwd).unwrap().to_string_lossy().into_owned();
        if end["type"] == "turn_failed" {
            assert!(!end["error"].as_str().unwrap().is_empty());
            assert!(requests(&d.dir).iter().all(|r| r["directory"] != want.as_str()), "refused means nothing was sent for it");
        } else {
            let sent: Vec<Value> = requests(&d.dir).into_iter().filter(|r| r["auth"] == true && r["path"].as_str().is_some_and(|p| p.starts_with("/session"))).collect();
            assert!(sent.iter().all(|r| r["directory"] == want.as_str() && r["headerDirectory"] == want.as_str()), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn opencode_sends_the_system_prompt_only_when_set() {
        // The Token Saver prompts are always on, so `system` is present even with an empty default;
        // the empty-string case (field omitted) is the unit test on `prompt_body`.
        let d = start_opencode(unique_dir("ocsys"), "text", false, &[("PASEO_DEFAULT_SYSTEM_PROMPT", "SYSPROMPT-MARKER")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert!(prompt_bodies(&d.dir)[0]["system"].as_str().unwrap().contains("SYSPROMPT-MARKER"));
        drop(ws);
        drop(d);
        let d = start_opencode(unique_dir("ocsys2"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert!(!prompt_bodies(&d.dir)[0]["system"].as_str().unwrap_or("").contains("SYSPROMPT-MARKER"));
    }

    #[tokio::test]
    async fn opencode_two_agents_streaming_at_once_do_not_mix() {
        let d = start_opencode(unique_dir("ocmix"), "two_sessions", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let jobs = [("alpha", oc_config(&d.dir.join("a"), "build"), "alpha"), ("beta", oc_config(&d.dir.join("b"), "build"), "beta")];
        let done = run_many(&mut ws, &jobs).await;
        for (label, agent, end) in &done {
            assert_eq!(end["type"], "turn_completed", "{end}");
            let text = assistant_text(&timeline(&mut ws, agent).await);
            let other = if label == "alpha" { "beta" } else { "alpha" };
            assert!(text.contains(&format!("reply-to:{label}")) && !text.contains(other), "{label}: {text}");
        }
    }

    #[tokio::test]
    async fn opencode_stop_aborts_and_cancels() {
        let d = start_opencode(unique_dir("ocstop"), "hang", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "hi").await;
        wait_until("prompt sent", || prompt_bodies(&d.dir).len() == 1).await;
        send(&mut ws, session(json!({ "type": "cancel_agent_request", "requestId": "c1", "agentId": agent }))).await;
        let frames = turn_frames(&mut ws, &agent).await;
        let mut events = stream_events(&frames, &agent);
        events.extend(stream_events(&drain_for(&mut ws, 1500).await, &agent));
        let kinds = event_kinds(&events);
        assert_eq!(kinds.iter().filter(|k| *k == "turn_canceled").count(), 1, "{kinds:?}");
        assert!(!kinds.contains(&"turn_completed".to_string()) && !kinds.contains(&"turn_failed".to_string()), "{kinds:?}");
        assert_eq!(hits(&d.dir, "POST", "/session/ses_1/abort").len(), 1);
    }

    #[tokio::test]
    async fn opencode_stop_while_idle_is_a_no_op() {
        let d = start_opencode(unique_dir("ocstopidle"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let r = cancel(&mut ws, &agent).await;
        assert!(r["error"].is_null(), "{r}");
        let later = drain_for(&mut ws, 1000).await;
        assert!(!event_kinds(&stream_events(&later, &agent)).iter().any(|k| k == "turn_failed" || k == "turn_canceled"));
        assert!(hits(&d.dir, "POST", "/session/ses_1/abort").is_empty());
    }

    #[tokio::test]
    async fn opencode_session_error_fails_the_turn() {
        let d = start_opencode(unique_dir("ocerror"), "error", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let frames = turn_frames(&mut ws, &agent).await;
        let mut events = stream_events(&frames, &agent);
        let end = events.last().unwrap().clone();
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("provider exploded: boom-42"), "{end}");
        events.extend(stream_events(&drain_for(&mut ws, 1500).await, &agent));
        assert!(!event_kinds(&events).contains(&"turn_completed".to_string()), "the idle after the error adds nothing");
    }

    #[tokio::test]
    async fn opencode_prompt_http_error_fails_the_turn_with_the_body_text() {
        let d = start_opencode(unique_dir("ochttp"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "http-error please").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("boom-from-prompt"), "{end}");
    }

    #[tokio::test]
    async fn opencode_empty_turn_goes_through_the_retry_path() {
        let d = start_opencode(unique_dir("ocempty"), "empty", false, &[("PASEO_RETRY_MAX", "1"), ("PASEO_RETRY_BASE_SECS", "1")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "do it").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        let bodies = prompt_bodies(&d.dir);
        assert_eq!(bodies.len(), 2, "the prompt is sent again");
        assert_eq!(bodies[0]["parts"], bodies[1]["parts"]);
    }

    #[tokio::test]
    async fn opencode_server_death_mid_turn_fails_the_turn_and_next_turn_restarts() {
        let d = start_opencode(unique_dir("ocdie"), "die", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("OpenCode server exited") && error.contains("kaboom-from-fake"), "{error}");
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(spawn_count(&d.dir), 2);
    }

    #[tokio::test]
    async fn opencode_stream_drop_reconnects_and_finishes_the_turn() {
        let d = start_opencode(unique_dir("ocdrop"), "drop", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert!(hits(&d.dir, "GET", "/global/event").len() >= 2, "the stream was reopened");
        assert_eq!(assistant_text(&timeline(&mut ws, &agent).await), "part one part two");
        assert_eq!(spawn_count(&d.dir), 1, "a dropped stream does not restart the server");
    }

    #[tokio::test]
    async fn opencode_fallback_event_path_when_global_is_404() {
        let d = start_opencode(unique_dir("ocfallback"), "fallback", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert!(!hits(&d.dir, "GET", "/global/event").is_empty() && !hits(&d.dir, "GET", "/event").is_empty());
        assert_eq!(assistant_text(&timeline(&mut ws, &agent).await), "reply-to:hi");
    }

    #[tokio::test]
    async fn opencode_failed_abort_cancels_locally_and_next_turn_aborts_first() {
        let d = start_opencode(unique_dir("ocabortfail"), "abort_fails", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "hi").await;
        wait_until("prompt sent", || prompt_bodies(&d.dir).len() == 1).await;
        cancel(&mut ws, &agent).await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_canceled");
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        let log = requests(&d.dir);
        let at = |suffix: &str| -> Vec<usize> { log.iter().enumerate().filter(|(_, r)| r["method"] == "POST" && r["path"].as_str().is_some_and(|p| p.ends_with(suffix))).map(|(i, _)| i).collect() };
        let (aborts, prompts) = (at("/abort"), at("/prompt_async"));
        assert_eq!((aborts.len(), prompts.len()), (2, 2), "{log:?}");
        assert!(aborts[1] < prompts[1], "the second turn aborts the old one first");
    }

    /// The only test over 20 s: the 30 s call timeout is not configurable, so the
    /// fake holds the acknowledgement for 35 s.
    #[tokio::test]
    async fn opencode_slow_prompt_ack_is_not_sent_twice() {
        let d = start_opencode(unique_dir("ocslow"), "slow_ack", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        wait_until_secs("delivery check after the call timed out", 45, || !hits(&d.dir, "GET", "/session/ses_1/message").is_empty() && hits(&d.dir, "GET", "/session/ses_1/message").iter().any(|r| r["t"].as_u64() > prompt_bodies_time(&d.dir))).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(prompt_bodies(&d.dir).len(), 1, "no resend");
    }

    fn prompt_bodies_time(dir: &Path) -> Option<u64> {
        requests(dir).iter().find(|r| r["path"].as_str().is_some_and(|p| p.ends_with("/prompt_async"))).and_then(|r| r["t"].as_u64())
    }

    #[tokio::test]
    async fn opencode_image_attachment_sends_text_and_a_note() {
        let d = start_opencode(unique_dir("ocimage"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "build", "first").await;
        send(&mut ws, session(json!({ "type": "send_agent_message_request", "requestId": "m1", "agentId": agent, "text": "what is in this?", "images": [{ "data": "iVBORw0KGgo=", "mimeType": "image/png" }] }))).await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        let body = prompt_bodies(&d.dir).pop().unwrap();
        let parts = body["parts"].as_array().unwrap();
        assert!(parts.iter().all(|p| p["type"] == "text"), "{body}");
        let text = parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("what is in this?") && text.to_ascii_lowercase().contains("images are not supported"), "{text}");
        let items = timeline(&mut ws, &agent).await;
        assert!(items.iter().any(|i| i["type"] == "notification" && i["level"] == "warning"), "{items:?}");
    }

    #[tokio::test]
    async fn switching_provider_to_opencode_maps_mode_and_drops_session() {
        let d = start_opencode(unique_dir("ocswitch"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut agents = Vec::new();
        for (mode, want) in [("plan", "plan"), ("bypassPermissions", "bypassPermissions"), ("acceptEdits", "build")] {
            let id = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": mode }), "first question").await;
            let switched = set_model(&mut ws, &id, &format!("opencode:{MODEL}")).await;
            assert_eq!(switched["accepted"], true, "{switched}");
            agents.push((id, want));
        }
        for (id, want) in &agents {
            wait_until("switch saved", || agent_record(&d.dir, id)["provider"] == "opencode").await;
            let rec = agent_record(&d.dir, id);
            assert_eq!((rec["model"].as_str(), rec["modeId"].as_str()), (Some(MODEL), Some(*want)), "{rec}");
            assert!(rec["sessionId"].is_null() && rec["handoffPending"] == true, "{rec}");
        }
        let (id, _) = &agents[0];
        send_and_wait(&mut ws, id, "second question").await;
        let sent = prompt_bodies(&d.dir).pop().unwrap()["parts"][0]["text"].as_str().unwrap().to_string();
        assert!(sent.contains("User: first question") && sent.contains("second question"), "{sent}");
    }

    // ------------------------------------------------------------------
    // Permissions (AC 36-38, 50)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn opencode_permission_prompt_allow() {
        let d = start_opencode(unique_dir("ocallow"), "permission", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "plain").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        assert_eq!((request["provider"].as_str(), request["name"].as_str(), request["kind"].as_str()), (Some("opencode"), Some("bash"), Some("tool")), "{request}");
        assert_eq!(request["detail"]["type"], "shell", "{request}");
        assert!(request["detail"]["command"].as_str().unwrap().contains("echo hi"), "{request}");
        assert!(hits(&d.dir, "POST", "/permission/per_ses_1_1/reply").is_empty(), "nothing is answered before the user does");
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "allow").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        let replies = hits(&d.dir, "POST", "/permission/per_ses_1_1/reply");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["body"]["reply"], "once", "never `always`");
        let items = timeline(&mut ws, &agent).await;
        assert!(items.iter().any(|i| i["type"] == "tool_call" && i["callId"] == "call_p" && i["status"] == "completed"), "{items:?}");
    }

    /// Failure-mode table: a server without the current reply route gets the legacy route, once.
    #[tokio::test]
    async fn opencode_reply_falls_back_to_the_legacy_route_on_404() {
        let d = start_opencode(unique_dir("oclegacy"), "legacy_reply", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "plain").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "allow").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(hits(&d.dir, "POST", "/permission/per_ses_1_1/reply").len(), 1, "the current route is tried first, once");
        let legacy = hits(&d.dir, "POST", "/session/ses_1/permissions/per_ses_1_1");
        assert_eq!(legacy.len(), 1, "then the legacy route, once");
        assert_eq!(legacy[0]["body"]["response"], "once", "never `always`");
        let items = timeline(&mut ws, &agent).await;
        assert!(items.iter().any(|i| i["type"] == "tool_call" && i["callId"] == "call_p" && i["status"] == "completed"), "{items:?}");
    }

    #[tokio::test]
    async fn opencode_permission_deny_continues_and_tool_fails() {
        let d = start_opencode(unique_dir("ocdeny"), "permission", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "plain").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "deny").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed", "the turn continues after a denial");
        assert_eq!(hits(&d.dir, "POST", "/permission/per_ses_1_1/reply")[0]["body"]["reply"], "reject");
        let items = timeline(&mut ws, &agent).await;
        assert!(items.iter().any(|i| i["type"] == "tool_call" && i["callId"] == "call_p" && i["status"] == "failed"), "{items:?}");
    }

    #[tokio::test]
    async fn opencode_cancel_and_server_death_clear_pending_permission() {
        let d = start_opencode(unique_dir("ocpending"), "permission", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "plain").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        let id = request["id"].as_str().unwrap().to_string();
        send(&mut ws, session(json!({ "type": "cancel_agent_request", "requestId": "c1", "agentId": agent }))).await;
        let mut frames = turn_frames(&mut ws, &agent).await;
        frames.extend(drain_for(&mut ws, 1000).await);
        assert!(frames.iter().any(|m| m["type"] == "agent_permission_resolved" && m["payload"]["requestId"] == id.as_str()), "the prompt is cleared");
        assert_eq!(stream_events(&frames, &agent).iter().filter(|e| e["type"] == "turn_canceled").count(), 1);
        answer_permission(&mut ws, &agent, &id, "allow").await;
        drain_for(&mut ws, 1000).await;
        assert!(hits(&d.dir, "POST", "/permission/per_ses_1_1/reply").is_empty(), "a late answer posts nothing");

        // Second turn: the server dies while the request is pending.
        say(&mut ws, &agent, "plain again").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        let id = request["id"].as_str().unwrap().to_string();
        signal(pid_in(&d.dir, "opencode-pid").unwrap(), libc::SIGKILL);
        let mut frames = turn_frames(&mut ws, &agent).await;
        frames.extend(drain_for(&mut ws, 1000).await);
        let end = stream_events(&frames, &agent).pop().unwrap();
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(frames.iter().any(|m| m["type"] == "agent_permission_resolved" && m["payload"]["requestId"] == id.as_str()));
        answer_permission(&mut ws, &agent, &id, "allow").await;
        drain_for(&mut ws, 500).await;
        assert!(hits(&d.dir, "POST", "/permission/per_ses_1_2/reply").is_empty());
    }

    #[tokio::test]
    async fn opencode_bypass_rejects_external_directory_and_secret_reads() {
        let d = start_opencode(unique_dir("ocsecret"), "permission_secret", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "bypassPermissions", "go").await;
        let frames = turn_frames(&mut ws, &agent).await;
        assert!(permission_requests(&frames, &agent).is_empty(), "rejected without asking the user");
        for i in 0..3 {
            let replies = hits(&d.dir, "POST", &format!("/permission/per_ses_1_s{i}/reply"));
            assert_eq!(replies.len(), 1, "request {i}");
            assert_eq!(replies[0]["body"]["reply"], "reject", "request {i}");
        }
    }

    #[tokio::test]
    async fn opencode_bypass_applies_only_to_the_live_bypass_turn() {
        let d = start_opencode(unique_dir("oclive"), "permission", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let bypass = new_agent(&mut ws, &d.dir.join("a"), "bypassPermissions", "plain").await;
        assert_eq!(end_of_turn(&mut ws, &bypass).await["type"], "turn_completed");
        assert_eq!(hits(&d.dir, "POST", "/permission/per_ses_1_1/reply")[0]["body"]["reply"], "once");
        // A request that arrives after the bypass turn ended is not answered.
        say(&mut ws, &bypass, "late").await;
        assert_eq!(end_of_turn(&mut ws, &bypass).await["type"], "turn_completed");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(requests(&d.dir).iter().all(|r| !r["path"].as_str().unwrap_or("").contains("per_late")), "late request was answered");
        // A build-mode agent on the same server still gets asked.
        let build = new_agent(&mut ws, &d.dir.join("b"), "build", "plain").await;
        let request = wait_for_permission(&mut ws, &build).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(hits(&d.dir, "POST", "/permission/per_ses_2_3/reply").is_empty(), "not auto-allowed");
        answer_permission(&mut ws, &build, request["id"].as_str().unwrap(), "allow").await;
        assert_eq!(end_of_turn(&mut ws, &build).await["type"], "turn_completed");
    }

    #[tokio::test]
    async fn opencode_events_for_foreign_sessions_get_no_reply_and_no_usage() {
        let d = start_opencode(unique_dir("ocforeign"), "foreign_session", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "bypassPermissions", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(requests(&d.dir).iter().all(|r| !r["path"].as_str().unwrap_or("").contains("per_foreign")), "a foreign request was answered");
        let text = assistant_text(&timeline(&mut ws, &agent).await);
        assert!(text.contains("own answer") && !text.contains("FOREIGN-TEXT") && !text.contains("WRONG-DIR-TEXT"), "{text}");
        let cards = usage_cards(&mut ws).await;
        let card = cards.iter().find(|c| c["id"] == "opencode:fakeprov/fake-model").unwrap();
        assert_eq!(balance(card, "tokens-all"), 10, "only the agent's own step is booked: {card}");
    }

    // ------------------------------------------------------------------
    // Environment, config, secrets, status (AC 43-47, 52)
    // ------------------------------------------------------------------

    fn allowlisted(name: &str) -> bool {
        const EXACT: &[&str] = &[
            "PATH", "HOME", "LANG", "TERM", "TMPDIR", "USER", "SHELL", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy", "SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS",
            "CURL_CA_BUNDLE", "GH_TOKEN",
        ];
        EXACT.contains(&name) || name.starts_with("LC_") || name.starts_with("XDG_")
    }

    #[tokio::test]
    async fn opencode_child_has_only_allowlisted_variables_and_the_log_has_no_secret() {
        let secrets = [
            ("PASEO_ZILONG_API_KEY", "dummy-zilong-key"),
            ("PASEO_LITE_MCP_TOKEN", "dummy-mcp-token"),
            ("CODEX_API_KEY", "dummy-codex-key"),
            ("ANTHROPIC_API_KEY", "dummy-anthropic-key"),
            ("OPENAI_API_KEY", "dummy-openai-key"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "dummy-oauth-token"),
            ("FEIYI_BACKUP_PASSPHRASE", "dummy-passphrase"),
            ("OPENCODE_SERVER_PASSWORD", "dummy-parent-password"),
            ("OPENCODE_CONFIG_CONTENT", "dummy-parent-config"),
        ];
        let kept = [("GH_TOKEN", "dummy-gh-token"), ("HTTPS_PROXY", "http://127.0.0.1:9"), ("LC_ALL", "C"), ("RANDOM_THING", "dummy-random"), ("PASEO_LOG_CONSOLE_LEVEL", "debug"), ("PASEO_ZILONG_MCP_URL", "http://127.0.0.1:9/mcp")];
        let mut env: Vec<(&str, &str)> = secrets.to_vec();
        env.extend(kept);
        let dir = unique_dir("ocenv");
        let d = {
            let bin = fake_opencode(&dir, "text", false);
            let mut all = env.clone();
            let bin_text = bin.display().to_string();
            all.push(("PASEO_OPENCODE_BIN", &bin_text));
            let home = dir.join("userhome");
            std::fs::create_dir_all(&home).unwrap();
            let home_text = home.display().to_string();
            all.push(("HOME", &home_text));
            start_with(dir, Some("dummy-daemon-password"), "ok", &all)
        };
        let mut ws = connect(d.port).await;
        hello(&mut ws, Some("dummy-daemon-password")).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;

        let dump = read(&d.dir, "opencode-env");
        let child: HashMap<&str, &str> = dump.lines().filter_map(|l| l.split_once('=')).filter(|(k, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(k)).collect();
        let mut expected: Vec<String> = std::env::vars().map(|(k, _)| k).chain(env.iter().map(|(k, _)| k.to_string())).filter(|k| allowlisted(k)).collect();
        expected.extend(["OPENCODE_SERVER_PASSWORD", "OPENCODE_CONFIG_CONTENT", "OPENCODE_DISABLE_AUTOUPDATE"].map(String::from));
        expected.sort();
        expected.dedup();
        let mut got: Vec<String> = child.keys().map(|k| k.to_string()).collect();
        got.sort();
        assert_eq!(got, expected, "the child's variables are the allowlist plus the three OpenCode ones");
        assert_eq!(child["GH_TOKEN"], "dummy-gh-token");
        assert_eq!(child["OPENCODE_DISABLE_AUTOUPDATE"], "1");
        let password = child["OPENCODE_SERVER_PASSWORD"].to_string();
        assert!(password.len() >= 16 && password != "dummy-parent-password" && password != "dummy-daemon-password", "random per launch: {password}");
        let config = read(&d.dir, "opencode-config");
        assert!(serde_json::from_str::<Value>(&config).is_ok() && config != "dummy-parent-config", "{config}");

        // No secret value anywhere the daemon or the child wrote.
        let status = mcp_tool(&d, "daemon_status").to_string();
        let processes = mcp_tool(&d, "agent_processes");
        let everything = format!("{dump}\n{config}\n{}\n{status}\n{processes}", read(&d.dir, "daemon.log"));
        for (_, value) in secrets.iter().filter(|(k, _)| !k.starts_with("OPENCODE_")).chain(&[("", "dummy-daemon-password")]) {
            assert!(!everything.contains(value), "{value} leaked");
        }
        for text in [read(&d.dir, "daemon.log"), status, processes.to_string()] {
            assert!(!text.contains(&password) && !text.contains("Bearer dummy"), "the server password or a bearer value leaked");
        }
        let running = &processes["opencode"];
        assert_eq!(running["running"], true, "{processes}");
        assert_eq!(running["pid"].as_i64(), pid_in(&d.dir, "opencode-pid").map(i64::from), "{running}");
        for field in ["generation", "port", "portSource", "sse", "startedAt", "restarts", "portRaceRetries", "modelCache", "binaryAvailable", "activeTurns", "idleSecs"] {
            assert!(running.get(field).is_some(), "debug_status lacks {field}: {running}");
        }
    }

    #[tokio::test]
    async fn opencode_config_carries_permissions_and_a_key_file_reference() {
        let env = [("PASEO_ZILONG_MCP_URL", "http://127.0.0.1:9/mcp"), ("PASEO_ZILONG_API_KEY", "dummy-zilong-key")];
        let d = start_opencode(unique_dir("occonfig"), "text", false, &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let text = read(&d.dir, "opencode-config");
        let config: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(config["permission"], json!({ "bash": "ask", "edit": "ask", "write": "ask", "webfetch": "ask", "read": "ask", "external_directory": "ask" }));
        assert_eq!(config["agent"]["build"]["permission"], config["permission"], "a project config cannot loosen the build agent");
        assert_eq!(config["agent"]["plan"]["permission"]["edit"], "deny");
        assert_eq!(config["agent"]["plan"]["permission"]["write"], "deny");
        let key_file = d.dir.join("home").join("opencode-zilong.key");
        let zilong = &config["mcp"]["zilong-router"];
        assert_eq!((zilong["type"].as_str(), zilong["url"].as_str()), (Some("remote"), Some("http://127.0.0.1:9/mcp")), "{config}");
        assert_eq!(zilong["headers"]["Authorization"], format!("Bearer {{file:{}}}", key_file.display()));
        assert!(config["mcp"].get("feiyi").is_none(), "the debug MCP server is never passed");
        assert_eq!(std::fs::read_to_string(&key_file).unwrap(), "dummy-zilong-key");
        assert_eq!(std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!text.contains("dummy-zilong-key") && !read(&d.dir, "opencode-env").contains("dummy-zilong-key"));
        drop(ws);
        drop(d);

        let d = start_opencode(unique_dir("occonfig2"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let config: Value = serde_json::from_str(&read(&d.dir, "opencode-config")).unwrap();
        assert_eq!(config["permission"]["bash"], "ask");
        assert!(config.get("mcp").map_or(true, |m| m.as_object().is_some_and(|o| o.is_empty())), "no MCP entries without an MCP server: {config}");
    }

    fn snapshot(root: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, u64, std::time::SystemTime)>) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for e in entries.flatten() {
                let meta = e.metadata().unwrap();
                out.push((e.path().strip_prefix(root).unwrap().display().to_string(), meta.len(), meta.modified().unwrap()));
                if meta.is_dir() {
                    walk(&e.path(), root, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    #[tokio::test]
    async fn opencode_never_writes_the_users_config_dir() {
        let dir = unique_dir("ocuser");
        for sub in ["userhome/.config/opencode", "userhome/.local/share/opencode", "xdg-config/opencode", "xdg-data/opencode"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("userhome/.config/opencode/opencode.json"), "{}").unwrap();
        std::fs::write(dir.join("xdg-config/opencode/opencode.json"), "{}").unwrap();
        std::fs::write(dir.join("xdg-data/opencode/auth.json"), "{\"dummy\":true}").unwrap();
        let roots: Vec<PathBuf> = ["userhome/.config/opencode", "userhome/.local/share/opencode", "xdg-config/opencode", "xdg-data/opencode"].iter().map(|s| dir.join(s)).collect();
        let before: Vec<_> = roots.iter().map(|r| snapshot(r)).collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut d = start_opencode(dir, "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        signal(d.child.id() as i32, libc::SIGTERM);
        wait_until("daemon exit", || matches!(d.child.try_wait(), Ok(Some(_)))).await;
        let after: Vec<_> = roots.iter().map(|r| snapshot(r)).collect();
        assert_eq!(before, after, "files, sizes and mtimes in the OpenCode config and data dirs are unchanged");
    }

    /// Hand-run against a real install:
    ///   OPENCODE_REAL_BIN=/path/opencode OPENCODE_REAL_MODEL=provider/free-model \
    ///     cargo test --test e2e -- --ignored opencode_real_binary --nocapture
    /// Prints the version and the daemon's debug_status for comparison with the fixtures
    /// (plan section 12: stream path, event shapes, routes, ready line, password, `{file:}`).
    #[tokio::test]
    #[ignore = "needs a real opencode install and a free model; run by hand"]
    async fn opencode_real_binary() {
        let (Ok(bin), Ok(model)) = (std::env::var("OPENCODE_REAL_BIN"), std::env::var("OPENCODE_REAL_MODEL")) else { return };
        let version = Command::new(&bin).arg("--version").output().expect("opencode --version");
        println!("opencode version: {}", String::from_utf8_lossy(&version.stdout).trim());
        let d = start_with(unique_dir("ocreal"), None, "ok", &[("PASEO_OPENCODE_BIN", &bin)]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent_with(&mut ws, &d.dir.join("work"), "build", &model, "Reply with the single word: ok").await;
        let end = end_of_turn(&mut ws, &agent).await;
        println!("debug_status: {}", mcp_tool(&d, "agent_processes")["opencode"]);
        println!("timeline: {:?}", timeline(&mut ws, &agent).await);
        assert_eq!(end["type"], "turn_completed", "{end}");
    }

    #[tokio::test]
    async fn opencode_step_without_cost_shows_no_cost_reported() {
        let d = start_opencode(unique_dir("ocnocost"), "no_cost", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        let cards = usage_cards(&mut ws).await;
        let card = cards.iter().find(|c| c["id"] == "opencode:fakeprov/fake-model").unwrap_or_else(|| panic!("no model card in {cards:?}"));
        assert_eq!(balance(card, "tokens-all"), 15, "{card}");
        assert_eq!(balance(card, "cost-all").as_f64(), Some(0.0), "{card}");
        assert!(card["report"]["details"].to_string().contains("no cost reported"), "{card}");
    }

    #[tokio::test]
    async fn opencode_daemon_restart_resumes_by_session_id() {
        let d = start_opencode(unique_dir("ocrestart"), "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        wait_until("session saved", || agent_record(&d.dir, &agent)["sessionId"] == "ses_1").await;
        let leader = pid_in(&d.dir, "opencode-pid").unwrap();
        let mut d = d;
        d.child.kill().unwrap();
        let _ = d.child.wait();
        let dir = d.dir.clone();
        std::mem::forget(d);
        wait_until("the server died with the daemon", || !alive(leader)).await;
        truncate_requests(&dir);

        let d = start_opencode(dir, "text", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        say(&mut ws, &agent, "after the restart").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(hits(&d.dir, "POST", "/session/ses_1/prompt_async").len(), 1, "the stored id is used");
        assert!(hits(&d.dir, "POST", "/session").is_empty());
        assert_eq!(spawn_count(&d.dir), 2, "one server per daemon run");
    }

    // ------------------------------------------------------------------
    // Review fixes: cold-start cancel, failed replies, secrets, password check, timeouts
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn opencode_cancel_during_the_cold_start_ends_the_turn_before_any_prompt() {
        let d = start_opencode(unique_dir("occold"), "slow_connect", false, &[("PASEO_OPENCODE_KEEP_WARM", "false")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "plain").await;
        wait_until("the server was spawned", || spawn_count(&d.dir) == 1).await;
        send(&mut ws, session(json!({ "type": "cancel_agent_request", "requestId": "c1", "agentId": agent }))).await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_canceled");
        assert!(prompt_bodies(&d.dir).is_empty(), "the canceled prompt was never sent");
    }

    #[tokio::test]
    async fn opencode_a_permission_reply_that_keeps_failing_fails_the_turn() {
        for mode in ["build", "bypassPermissions"] {
            let d = start_opencode(unique_dir(&format!("ocreplyfail{mode}")), "reply_fails", false, &[]);
            let mut ws = connect(d.port).await;
            hello(&mut ws, None).await;
            let agent = new_agent(&mut ws, &d.dir.join("work"), mode, "plain").await;
            if mode == "build" {
                let request = wait_for_permission(&mut ws, &agent).await;
                answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "allow").await;
            }
            let end = end_of_turn(&mut ws, &agent).await;
            assert_eq!(end["type"], "turn_failed", "{mode}: {end}");
            assert!(end["error"].as_str().unwrap().contains("could not answer a permission request"), "{mode}: {end}");
            assert_eq!(hits(&d.dir, "POST", "/permission/per_ses_1_1/reply").len(), 2, "{mode}: tried, then once more");
            assert_eq!(hits(&d.dir, "POST", "/session/ses_1/abort").len(), 1, "{mode}: the session is aborted");
        }
    }

    #[tokio::test]
    async fn opencode_external_directory_is_asked_outside_bypass() {
        let d = start_opencode(unique_dir("ocextask"), "permission_secret", false, &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "go").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        assert_eq!(request["name"], "external_directory", "{request}");
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "deny").await;
        let frames = turn_frames(&mut ws, &agent).await;
        assert!(permission_requests(&frames, &agent).is_empty(), "the secret reads are still rejected without a prompt");
        for i in 0..3 {
            let replies = hits(&d.dir, "POST", &format!("/permission/per_ses_1_s{i}/reply"));
            assert_eq!(replies.len(), 1, "request {i}");
            assert_eq!(replies[0]["body"]["reply"], "reject", "request {i}");
        }
    }

    #[tokio::test]
    async fn opencode_server_that_ignores_the_password_is_not_used() {
        let d = start_opencode(unique_dir("ocnoauth"), "no_auth", false, &[("PASEO_OPENCODE_KEEP_WARM", "false")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("without the password"), "{end}");
        let pid = pid_in(&d.dir, "opencode-pid").unwrap();
        wait_until("the server was stopped", || !alive(pid)).await;
        assert!(requests(&d.dir).iter().all(|r| r["auth"] == false), "the password was never sent");
        assert_eq!(spawn_count(&d.dir), 1);
    }

    #[tokio::test]
    async fn opencode_key_file_goes_with_the_server_and_returns_with_the_next_one() {
        let env = [("PASEO_ZILONG_MCP_URL", "http://127.0.0.1:9/mcp"), ("PASEO_ZILONG_API_KEY", "dummy-zilong-key"), ("PASEO_OPENCODE_KEEP_WARM", "false"), ("PASEO_OPENCODE_IDLE_SECS", "1")];
        let d = start_opencode(unique_dir("ockeyfile"), "text", false, &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "build", "hi").await;
        let key_file = d.dir.join("home").join("opencode-zilong.key");
        assert!(key_file.exists());
        wait_until("the key file is removed with the idle server", || !key_file.exists()).await;
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(std::fs::read_to_string(&key_file).unwrap(), "dummy-zilong-key", "rewritten for the next server");
    }

    #[tokio::test]
    async fn opencode_dead_event_stream_fails_the_turn_and_stops_the_server() {
        let d = start_opencode(unique_dir("ocdead"), "dead_stream", false, &[("PASEO_OPENCODE_TEST_TIMEOUTS", "1500"), ("PASEO_OPENCODE_KEEP_WARM", "false")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "go").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("lost the connection"), "{end}");
        let pid = pid_in(&d.dir, "opencode-pid").unwrap();
        wait_until("the server was stopped", || !alive(pid)).await;
    }

    #[tokio::test]
    async fn opencode_abort_that_never_ends_the_turn_is_ended_after_the_fallback() {
        let d = start_opencode(unique_dir("ocabortwait"), "abort_hangs", false, &[("PASEO_OPENCODE_TEST_TIMEOUTS", "1000")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "build", "go").await;
        wait_until("the prompt went out", || prompt_bodies(&d.dir).len() == 1).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let asked = Instant::now();
        send(&mut ws, session(json!({ "type": "cancel_agent_request", "requestId": "c1", "agentId": agent }))).await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_canceled");
        assert!(asked.elapsed() >= Duration::from_millis(900), "ended by the fallback, not at once: {:?}", asked.elapsed());
        assert_eq!(hits(&d.dir, "POST", "/session/ses_1/abort").len(), 1);
    }

    #[tokio::test]
    async fn opencode_silent_turn_is_failed_by_the_stall_watchdog() {
        let d = start_opencode(unique_dir("ocstall"), "stall", false, &[("PASEO_STALL_SECS", "1"), ("PASEO_RETRY_MAX", "1"), ("PASEO_RETRY_BASE_SECS", "1")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "build", "go").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("no output for"), "{end}");
    }
}
