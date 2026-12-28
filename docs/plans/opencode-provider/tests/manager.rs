// Goes into the existing `mod tests` of src/manager.rs (steps 1 and 7). `use super::*;` is already there.
// Add the first two tests next to `modes_map_to_the_nearest_equivalent`, which stays as it is.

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
    fn cli_of_and_cli_label_are_three_way() {
        assert_eq!((cli_of("claude"), cli_of("codex"), cli_of("opencode")), ("claude", "codex", "opencode"));
        assert_eq!(cli_of("anything-else"), "claude");
        assert_eq!(cli_label("opencode"), "OpenCode");
        assert_eq!((cli_label("codex"), cli_label("claude")), ("Codex", "Claude Code"));
    }

    #[test]
    fn may_start_table() {
        for (active, cli, want) in [
            (None, "codex", true), (Some("codex"), "codex", true), (Some("claude"), "codex", false), (Some("opencode"), "codex", false),
            (None, "opencode", false), (Some("opencode"), "opencode", true), (Some("claude"), "opencode", false), (Some("codex"), "opencode", false),
        ] {
            assert_eq!(may_start(active, cli), want, "active {active:?}, listing {cli}");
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

    // ASSUMED: the pure decision `pump` makes at the top of each loop iteration is
    // `must_wait_for_opencode(next_cli: &str, opencode_stopping: bool) -> bool`.
    #[test]
    fn pump_waits_while_opencode_is_stopping() {
        for cli in ["claude", "codex"] {
            assert!(must_wait_for_opencode(cli, true), "{cli} must not start while the OpenCode group is dying");
            assert!(!must_wait_for_opencode(cli, false));
        }
        assert!(!must_wait_for_opencode("opencode", true), "OpenCode itself is not held back by its own stop");
        assert!(!must_wait_for_opencode("opencode", false));
    }
