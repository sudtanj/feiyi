// Goes into src/providers/opencode.rs (new file, step 6).
// Signatures are the ones in plan section 3.3. Where the plan leaves one open the test says ASSUMED:
// the engineer keeps the behaviour and adjusts the call. Covered by e2e instead of here: the 256 KiB
// output drain (`opencode_output_over_64_kib_does_not_block_the_child`) and the 60 s dead-stream timer.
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
        assert_eq!(pick_port(Some(busy)).unwrap(), busy);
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
