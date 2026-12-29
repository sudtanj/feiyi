// Goes into the existing `mod tests` of src/providers/mod.rs (step 1). `use super::*;` is already there.
// Replace `only_known_providers_are_supported` with the first test below (it adds antigravity).

    #[test]
    fn only_known_providers_are_supported() {
        assert!(is_supported("claude") && is_supported("codex") && is_supported("opencode") && is_supported("antigravity"));
        for no in ["gemini", "agy", "Antigravity", "antigravity ", "", "claude-code", "ANTIGRAVITY"] {
            assert!(!is_supported(no), "{no:?}");
        }
    }

    #[test]
    fn antigravity_modes_and_default() {
        let modes = modes_for("antigravity");
        assert_eq!(modes, antigravity_modes());
        let ids: Vec<&str> = modes.as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["default", "acceptEdits", "plan", "bypassPermissions"]);
        assert_eq!(default_mode("antigravity"), "default");
        assert_eq!(modes, claude_modes(), "the four Claude rows, so the app shows its danger styling for bypass");
        let bypass = modes.as_array().unwrap().iter().find(|m| m["id"] == "bypassPermissions").unwrap();
        assert!(bypass["description"].as_str().unwrap().contains("Never ask (dangerous)"), "{bypass}");
    }

    #[test]
    fn the_other_providers_keep_their_modes_and_defaults() {
        assert_eq!(modes_for("claude"), claude_modes());
        assert_eq!(modes_for("codex"), codex_modes());
        assert_eq!(modes_for("opencode"), opencode_modes());
        assert_eq!((default_mode("claude"), default_mode("codex"), default_mode("opencode")), ("default", "auto", "build"));
    }

    #[test]
    fn cli_stopped_carries_antigravity() {
        assert!(matches!(ProviderEvent::CliStopped { cli: "antigravity" }, ProviderEvent::CliStopped { cli: "antigravity" }));
    }
