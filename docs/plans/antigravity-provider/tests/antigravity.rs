// Goes into src/providers/antigravity.rs (new file, step 3) as its `mod tests`.
// Signatures are ASSUMED: plan section 3.2 names the adapter's API but not these pure helpers.
// Keep the behaviour, change the call.
//   should_reap(idle: Duration, limit: Duration, turns: usize, perms: usize) -> bool   (idle kill only, no RSS input)
//   is_agy_acp(cmdline: &[u8], bin: &str) -> bool        (cmdline is /proc/<pid>/cmdline, NUL separated)
//   validate_cwd(cwd: &std::ffi::OsStr) -> Result<(), String>
//   Pending: new(), register(&mut self) -> (u64, tokio::sync::oneshot::Receiver<Result<Value, String>>),
//            resolve(&mut self, id: u64, r: Result<Value, String>) -> bool, fail_all(&mut self, why: &str), len(&self) -> usize
//   needs_cwd_restart(max_active: usize, running_turns: usize, spawn_cwd: Option<&str>, cwd: &str) -> bool
//   async fn read_line_capped<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R, max: usize) -> std::io::Result<Option<Line>>
//            enum Line { Text(Vec<u8>), TooLong(usize) }; None is EOF
//   Turn::new(mode: &str) -> Turn with pub fields `mode: String`, `accepting: bool`; begin_prompt(&mut self), end_prompt(&mut self);
//   update_applies(turn: Option<&Turn>) -> bool
//   enum AbortAction { KillGroup, EndTurnOnly }; abort_action(turns: usize) -> AbortAction     (D8)
//   async fn with_timeout<T>(method: &str, limit: Duration, fut: impl Future<Output = Result<T, String>>) -> Result<T, String> (D14)
//   acp_mode(app_mode: &str) -> &'static str; missing_binary_message(bin: &str) -> String
//   exit_message(code: Option<i32>, signal: Option<i32>, tail: &str) -> String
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
}
