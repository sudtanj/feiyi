// Goes into `mod opencode_e2e` of tests/e2e.rs (step 6a; it needs that module's private helpers).
// It also needs one line in `opencode_e2e::serve`, before the scenario match, so the fake server can ignore SIGTERM:
//
//     let scenario = match scenario.strip_suffix("_slow_term") { Some(base) => { install_slow_term(); base.to_string() } None => scenario };
//
// `install_slow_term` is the top-level function in the Antigravity e2e block. This is B-1 for OpenCode: with the
// OpenCode group slow to die, a turn for another CLI must not start until it is gone, even when the switch and the
// stop happen in the same queue pass. It should fail on today's pump and pass after step 0b2.
// `wrappers` here is the OpenCode module's own helper (claude and codex recording wrappers).

    #[tokio::test]
    #[ignore = "test-first"]
    async fn opencode_switch_waits_for_a_slow_stop() {
        let dir = unique_dir("ocslowterm");
        let (claude, codex) = wrappers(&dir);
        let env = [("PASEO_CLAUDE_BIN", claude.to_str().unwrap()), ("PASEO_CODEX_BIN", codex.to_str().unwrap())];
        let d = start_opencode(dir, "text_slow_term", false, &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        chat(&mut ws, &cwd, "build", "hi").await;
        create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "now claude").await;
        let saw = read(&d.dir, "saw");
        assert!(saw.contains("claude: opencode=gone"), "Claude started while the slow OpenCode group was still dying: {saw}");
    }
