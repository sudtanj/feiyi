// Goes into the `mod tests` of src/config.rs (step 1; the OpenCode change already added one). `use super::*;` is there.
// Field names come from plan section 2: antigravity_bin, antigravity_idle, antigravity_max_active,
// antigravity_keep_warm, antigravity_timeouts. Settings read from the environment are covered by the e2e tests (idle, max_active,
// keep_warm, test timeouts): Config::load only reads the process environment, which a unit test must not change. HELP is the
// private const in main.rs, visible from child modules.

    #[test]
    fn antigravity_defaults() {
        for var in ["PASEO_ANTIGRAVITY_BIN", "PASEO_ANTIGRAVITY_KEEP_WARM", "PASEO_ANTIGRAVITY_IDLE_SECS", "PASEO_ANTIGRAVITY_MAX_ACTIVE", "PASEO_ANTIGRAVITY_TEST_TIMEOUTS"] {
            assert!(std::env::var(var).is_err(), "{var} is set in the test environment");
        }
        let cfg = Config::load(&[]);
        assert_eq!(cfg.antigravity_bin, "agy");
        assert!(!cfg.antigravity_keep_warm, "off, unlike the other CLIs");
        assert_eq!(cfg.antigravity_idle, Duration::from_secs(120), "below the 300 of the other CLIs");
        assert_eq!(cfg.antigravity_max_active, crate::capacity::Mode::Fixed(1));
        assert_eq!(cfg.antigravity_timeouts.stage, Duration::from_secs(30));
        assert_eq!(cfg.antigravity_timeouts.perm, Duration::from_secs(600));
    }

    #[test]
    fn the_readme_lists_the_four_antigravity_variables_with_their_defaults() {
        let readme = include_str!("../README.md");
        for (var, default) in [("PASEO_ANTIGRAVITY_BIN", "agy"), ("PASEO_ANTIGRAVITY_KEEP_WARM", "false"), ("PASEO_ANTIGRAVITY_IDLE_SECS", "120"), ("PASEO_ANTIGRAVITY_MAX_ACTIVE", "1")] {
            let row = readme.lines().find(|l| l.starts_with('|') && l.contains(var)).unwrap_or_else(|| panic!("{var} has no settings row"));
            assert!(row.contains(default), "{var} default {default}: {row}");
        }
        assert!(!readme.contains("PASEO_ANTIGRAVITY_TEST_TIMEOUTS"), "the test-only variable stays out of the README");
        for needle in ["agy login --no-browser", "AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "GEMINI_API_KEY", "1.5.1", "DBUS_SESSION_BUS_ADDRESS", "probably out of memory", "What Antigravity lacks"] {
            assert!(readme.contains(needle), "README must mention {needle}");
        }
        assert!(readme.contains("fourth"), "names Antigravity as the fourth provider");
    }

    #[test]
    fn help_lists_the_antigravity_variables() {
        let help = crate::HELP;
        for var in ["PASEO_ANTIGRAVITY_BIN", "PASEO_ANTIGRAVITY_KEEP_WARM", "PASEO_ANTIGRAVITY_IDLE_SECS", "PASEO_ANTIGRAVITY_MAX_ACTIVE", "PASEO_ANTIGRAVITY_TEST_TIMEOUTS"] {
            assert!(help.contains(var), "--help must list {var}");
        }
    }
