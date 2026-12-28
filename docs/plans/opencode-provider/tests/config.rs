// Remaining config test: paste into the tests module of src/config.rs when step 10 adds the README rows.
    #[test]
    fn the_readme_lists_the_five_variables_with_their_defaults() {
        let readme = include_str!("../README.md");
        for var in ["PASEO_OPENCODE_BIN", "PASEO_OPENCODE_KEEP_WARM", "PASEO_OPENCODE_IDLE_SECS", "PASEO_OPENCODE_MAX_ACTIVE", "PASEO_OPENCODE_PORT"] {
            let row = readme.lines().find(|l| l.starts_with('|') && l.contains(var)).unwrap_or_else(|| panic!("{var} has no settings row"));
            assert!(row.contains("`") && row.len() > var.len() + 10, "{row}");
        }
        for (var, default) in [("PASEO_OPENCODE_BIN", "opencode"), ("PASEO_OPENCODE_KEEP_WARM", "true"), ("PASEO_OPENCODE_IDLE_SECS", "300"), ("PASEO_OPENCODE_MAX_ACTIVE", "auto")] {
            let row = readme.lines().find(|l| l.starts_with('|') && l.contains(var)).unwrap();
            assert!(row.contains(default), "{var} default {default}: {row}");
        }
        assert!(readme.contains("What OpenCode lacks") && readme.contains("OpenCode security"), "AC 48 sections");
        assert!(readme.contains("PASEO_OPENCODE_BIN") && readme.contains("opencode auth login"));
    }
