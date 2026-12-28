// Goes into the existing `mod tests` of src/providers/mod.rs (step 7). `use super::*;` is already there.
// Replace `only_known_providers_are_supported` with the first test below and add the rest.

    #[test]
    fn only_known_providers_are_supported() {
        assert!(is_supported("claude") && is_supported("codex") && is_supported("opencode"));
        for no in ["gemini", "", "OpenCode", "opencode ", "claude-code"] {
            assert!(!is_supported(no), "{no:?}");
        }
    }

    #[test]
    fn opencode_modes_and_default() {
        let modes = modes_for("opencode");
        assert_eq!(modes, opencode_modes());
        let ids: Vec<&str> = modes.as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["build", "plan", "bypassPermissions"]);
        assert_eq!(default_mode("opencode"), "build");
        let bypass = modes.as_array().unwrap().iter().find(|m| m["id"] == "bypassPermissions").unwrap();
        assert!(bypass["description"].as_str().unwrap().contains("Never ask (dangerous)"), "{bypass}");
        for m in modes.as_array().unwrap() {
            assert!(m["label"].as_str().is_some_and(|l| !l.is_empty()) && m["description"].as_str().is_some_and(|d| !d.is_empty()), "{m}");
        }
    }

    #[test]
    fn the_other_providers_keep_their_modes() {
        assert_eq!(modes_for("claude"), claude_modes());
        assert_eq!(modes_for("codex"), codex_modes());
        assert_eq!((default_mode("claude"), default_mode("codex")), ("default", "auto"));
    }

    #[test]
    fn cli_stopped_carries_its_cli() {
        let event = ProviderEvent::CliStopped { cli: "opencode" };
        assert!(matches!(event, ProviderEvent::CliStopped { cli: "opencode" }));
    }
