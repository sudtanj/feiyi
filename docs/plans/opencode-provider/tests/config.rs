// Goes into src/config.rs (step 1). The file has no test module yet: add this one at the end.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_defaults() {
        for var in ["PASEO_OPENCODE_BIN", "PASEO_OPENCODE_KEEP_WARM", "PASEO_OPENCODE_IDLE_SECS", "PASEO_OPENCODE_MAX_ACTIVE", "PASEO_OPENCODE_PORT"] {
            assert!(std::env::var(var).is_err(), "{var} is set in the test environment");
        }
        let cfg = Config::load(&[]);
        assert_eq!(cfg.opencode_bin, "opencode");
        assert!(cfg.opencode_keep_warm);
        assert_eq!(cfg.opencode_idle, Duration::from_secs(300));
        assert_eq!(cfg.opencode_max_active, crate::capacity::Mode::Auto);
        assert_eq!(cfg.opencode_port, None);
        assert_eq!((cfg.opencode_keep_warm, cfg.opencode_idle, cfg.opencode_max_active), (cfg.codex_keep_warm, cfg.codex_idle, cfg.codex_max_active), "same defaults as the Codex variables");
    }

    #[test]
    fn parse_port_accepts_only_a_usable_port() {
        assert_eq!(parse_port(Some("8123")), Some(8123));
        assert_eq!(parse_port(Some("65535")), Some(65535));
        assert_eq!(parse_port(Some("1")), Some(1));
        for bad in [Some("0"), Some("70000"), Some("65536"), Some("abc"), Some(""), Some("-1"), Some("12.5"), Some("8123x"), None] {
            assert_eq!(parse_port(bad), None, "{bad:?}");
        }
    }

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
}
