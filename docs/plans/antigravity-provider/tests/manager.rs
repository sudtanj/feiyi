// Goes into the existing `mod tests` of src/manager.rs (steps 0b, 0b2, 4). `use super::*;` is already there.
// Step 0b: the first test needs the three `old_*` copies below; paste them FIRST, from the pre-table code
// (the bodies are what main has after the OpenCode PR), and delete them with the test once the table has lived a release.
// ASSUMED names (plan section 4 gives the shapes, not the spellings):
//   struct Cli { name, label, plain, list_may_start, .. } and `fn cli_rows_for_tests() -> Vec<Cli>`: the four rows in fixed order
//   with inert stub handles; `Cli::stub(name: &'static str, handle: Arc<dyn CliHandle>) -> Cli` for the stopping tests
//   `fn row<'a>(rows: &'a [Cli], name: &str) -> &'a Cli`
//   `fn must_wait_for_stopping(next_cli: &str, rows: &[Cli]) -> bool`   (true when any row other than `next_cli` is_stopping())
//   `cli_of(&str) -> &'static str`, `cli_label(&str) -> &'static str` keep their signatures.
// The two renamed existing tests (must_wait_for_opencode -> must_wait_for_stopping, cli_of_and_cli_label_are_three_way ->
// ..._are_four_way) keep their assertions; antigravity is added to the second.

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

    // ---- step 0b: the table answers exactly what the old chains answered ----

    #[test]
    fn table_equals_the_old_chains_for_claude_codex_and_opencode() {
        let rows = cli_rows_for_tests();
        for provider in ["claude", "codex", "opencode", "gemini", "", "agy", "Codex", "claude-code"] {
            if provider == "antigravity" {
                continue;
            }
            assert_eq!(cli_of(provider), old_cli_of(provider), "cli_of({provider:?})");
        }
        for cli in ["claude", "codex", "opencode"] {
            assert_eq!(cli_label(cli), old_cli_label(cli), "label {cli}");
            for active in [None, Some("claude"), Some("codex"), Some("opencode")] {
                assert_eq!((row(&rows, cli).list_may_start)(active), old_may_start(active, cli), "list_may_start active {active:?} listing {cli}");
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
    fn the_antigravity_row() {
        let rows = cli_rows_for_tests();
        let names: Vec<&str> = rows.iter().map(|r| r.name).collect();
        assert_eq!(names, ["claude", "codex", "opencode", "antigravity"], "fixed order, Claude first, four unique names");
        assert_eq!((cli_of("antigravity"), cli_label("antigravity")), ("antigravity", "Antigravity"));
        for no in ["gemini", "agy", "Antigravity", "antigravity "] {
            assert_eq!(cli_of(no), "claude", "{no:?}");
        }
        let agy = row(&rows, "antigravity");
        assert!(agy.plain && row(&rows, "opencode").plain, "no compact, lead prompt or limit wait");
        assert!(!row(&rows, "codex").plain && !row(&rows, "claude").plain);
        for (active, want) in [(None, false), (Some("antigravity"), true), (Some("claude"), false), (Some("codex"), false), (Some("opencode"), false)] {
            assert_eq!((agy.list_may_start)(active), want, "antigravity never lists through a process unless it is active: {active:?}");
        }
        assert!(!(row(&rows, "codex").list_may_start)(Some("antigravity")), "codex does not start a listing while antigravity is active");
        assert!((row(&rows, "codex").list_may_start)(None) && (row(&rows, "codex").list_may_start)(Some("codex")));
    }

    // ---- step 0b2 and invariants 1 and 19: nothing starts while a group is dying ----

    fn rows_with(opencode: Arc<Stub>, antigravity: Arc<Stub>) -> Vec<Cli> {
        vec![Cli::stub("claude", Stub::new()), Cli::stub("codex", Stub::new()), Cli::stub("opencode", opencode), Cli::stub("antigravity", antigravity)]
    }

    #[test]
    fn a_turn_for_another_cli_waits_while_any_row_is_stopping() {
        let (oc, agy) = (Stub::new(), Stub::new());
        let rows = rows_with(oc.clone(), agy.clone());
        for next in ["claude", "codex", "opencode", "antigravity"] {
            assert!(!must_wait_for_stopping(next, &rows), "nothing is stopping: {next}");
        }
        agy.running.store(true, std::sync::atomic::Ordering::SeqCst);
        agy.shutdown();
        for next in ["claude", "codex", "opencode"] {
            assert!(must_wait_for_stopping(next, &rows), "{next} must not start while antigravity dies");
        }
        assert!(!must_wait_for_stopping("antigravity", &rows), "only rows other than the next one count");
        oc.running.store(true, std::sync::atomic::Ordering::SeqCst);
        oc.shutdown();
        assert!(must_wait_for_stopping("antigravity", &rows), "now opencode is stopping");
    }

    #[test]
    fn after_a_switch_that_starts_a_kill_the_same_pass_starts_nothing() {
        // The pump checks, runs switch_cli (which shuts the old CLI down), then checks again (B-1).
        let (oc, agy) = (Stub::new(), Stub::new());
        let rows = rows_with(oc.clone(), agy.clone());
        oc.running.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!must_wait_for_stopping("claude", &rows), "first check: nothing is stopping yet");
        row(&rows, "opencode").handle.as_ref().unwrap().shutdown();
        assert!(must_wait_for_stopping("claude", &rows), "second check, same pass: the kill just started, the head stays queued");
        oc.stopping.store(false, std::sync::atomic::Ordering::SeqCst);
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
            let rows: Vec<Cli> = names.iter().zip(&stubs).map(|(n, h)| Cli::stub(n, h.clone())).collect();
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
                assert!(!stubs.iter().enumerate().any(|(i, s)| i != want && s.is_stopping()) || !waits);
            }
        }
    }

    #[test]
    fn a_stopped_antigravity_cli_wakes_the_queue_without_naming_an_agent() {
        assert_eq!(other_event_agent(&ProviderEvent::CliStopped { cli: "antigravity" }), None);
    }

    // ---- mode map (AC 2, plan section 5) ----

    #[test]
    fn antigravity_modes_map_to_their_equivalents() {
        for (from, to, want) in [
            ("full-access", "antigravity", "bypassPermissions"),
            ("read-only", "antigravity", "plan"),
            ("auto", "antigravity", "default"),
            ("bypassPermissions", "antigravity", "bypassPermissions"),
            ("acceptEdits", "antigravity", "acceptEdits"),
            ("plan", "antigravity", "plan"),
            ("default", "antigravity", "default"),
            ("build", "antigravity", "default"),
            ("nonsense", "antigravity", "default"),
            ("bypassPermissions", "claude", "bypassPermissions"),
            ("acceptEdits", "codex", "auto"),
            ("plan", "codex", "read-only"),
            ("full-access", "opencode", "bypassPermissions"),
        ] {
            assert_eq!(equivalent_mode(from, to), want, "{from} on {to}");
        }
    }
