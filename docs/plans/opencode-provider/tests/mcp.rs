// Goes into the existing `mod tests` of src/mcp.rs (step 5). `use super::*;` and `fn debug(..)` are already there.
// Signatures from plan section 2: opencode_config(cfg) -> Option<String>, opencode_env(vars) -> Vec<(String, String)>,
// write_opencode_key_file(cfg) -> io::Result<Option<PathBuf>>. `opencode_env` is ASSUMED to take any
// `IntoIterator<Item = (String, String)>`.

    fn oc_cfg() -> Config {
        let mut cfg = Config::load(&[]);
        cfg.home = std::env::temp_dir().join(format!("feiyi-occfg-{}", crate::util::new_id()));
        std::fs::create_dir_all(&cfg.home).unwrap();
        cfg.zilong_mcp_url = None;
        cfg.zilong_api_key = None;
        cfg.debug_mcp = None;
        cfg
    }

    fn parsed(cfg: &Config) -> Value {
        serde_json::from_str(&opencode_config(cfg).expect("OpenCode always gets a config")).unwrap()
    }

    #[test]
    fn opencode_config_zilong_uses_a_file_reference() {
        let mut cfg = oc_cfg();
        cfg.zilong_mcp_url = Some("http://pi:20128/mcp".into());
        cfg.zilong_api_key = Some("sk-secret-dummy".into());
        let key_path = write_opencode_key_file(&cfg).unwrap().expect("a key file");
        let text = opencode_config(&cfg).unwrap();
        let config: Value = serde_json::from_str(&text).unwrap();
        let zilong = &config["mcp"]["zilong-router"];
        assert_eq!((zilong["type"].as_str(), zilong["url"].as_str()), (Some("remote"), Some("http://pi:20128/mcp")));
        assert_eq!(zilong["headers"]["Authorization"], format!("Bearer {{file:{}}}", key_path.display()));
        assert!(key_path.is_absolute() && key_path.starts_with(&cfg.home));
        assert!(!text.contains("sk-secret-dummy"), "the key itself is never in the string");
        cfg.zilong_api_key = None;
        assert!(parsed(&cfg)["mcp"]["zilong-router"].get("headers").is_none(), "no key, no headers");
        let _ = std::fs::remove_dir_all(&cfg.home);
    }

    #[test]
    fn opencode_config_never_has_the_feiyi_server() {
        let mut cfg = oc_cfg();
        for debug_on in [false, true] {
            cfg.debug_mcp = debug_on.then(|| debug("http://127.0.0.1:6768/mcp"));
            let text = opencode_config(&cfg).unwrap();
            assert!(!text.contains("\"feiyi\"") && !text.contains("t0ken") && !text.contains("6768"), "debug_mcp={debug_on}: {text}");
        }
        let _ = std::fs::remove_dir_all(&cfg.home);
    }

    #[test]
    fn opencode_config_without_mcp_has_permission_only() {
        let cfg = oc_cfg();
        let config = parsed(&cfg);
        assert_eq!(config["permission"], json!({ "bash": "ask", "edit": "ask", "write": "ask", "webfetch": "ask" }));
        assert_eq!(config["agent"]["plan"]["permission"]["edit"], "deny");
        assert_eq!(config["agent"]["plan"]["permission"]["write"], "deny");
        assert!(config.get("mcp").map_or(true, |m| m.as_object().is_some_and(|o| o.is_empty())), "{config}");
        let _ = std::fs::remove_dir_all(&cfg.home);
    }

    #[test]
    fn opencode_key_file_is_private_exact_rewritten_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let mut cfg = oc_cfg();
        assert_eq!(write_opencode_key_file(&cfg).unwrap(), None);
        cfg.zilong_api_key = Some("sk-one".into());
        let path = write_opencode_key_file(&cfg).unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"sk-one", "the exact bytes, no newline");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        cfg.zilong_api_key = Some("sk-two".into());
        assert_eq!(write_opencode_key_file(&cfg).unwrap().unwrap(), path);
        assert_eq!(std::fs::read(&path).unwrap(), b"sk-two");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        cfg.zilong_api_key = None;
        assert_eq!(write_opencode_key_file(&cfg).unwrap(), None);
        assert!(!path.exists(), "removed when no key is configured");
        let _ = std::fs::remove_dir_all(&cfg.home);
    }

    #[test]
    fn opencode_env_allowlist() {
        // The plan says "the first fourteen names" but lists fifteen; the fifteen are allowed.
        let allowed = ["PATH", "HOME", "LANG", "LC_ALL", "TERM", "TMPDIR", "XDG_CONFIG_HOME", "USER", "SHELL", "HTTPS_PROXY", "https_proxy", "NO_PROXY", "SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS", "GH_TOKEN"];
        let denied = [
            "PASEO_PASSWORD", "PASEO_ZILONG_API_KEY", "PASEO_LITE_MCP_TOKEN", "FEIYI_BACKUP_PASSPHRASE", "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_API_KEY", "ANTHROPIC_API_KEY", "OPENAI_API_KEY", "RANDOM_THING",
            "OPENCODE_SERVER_PASSWORD", "OPENCODE_CONFIG_CONTENT", "OPENCODE_DISABLE_AUTOUPDATE", "PASEO_OPENCODE_PORT", "LD_PRELOAD", "NODE_OPTIONS", "path", "XDGX", "LCALL",
        ];
        let vars: Vec<(String, String)> = allowed.iter().chain(denied.iter()).map(|k| (k.to_string(), format!("value-of-{k}"))).collect();
        let got = opencode_env(vars);
        let mut names: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
        names.sort_unstable();
        let mut want = allowed.to_vec();
        want.sort_unstable();
        assert_eq!(names, want);
        assert!(got.iter().all(|(k, v)| *v == format!("value-of-{k}")), "values pass through unchanged");
        let more = opencode_env(["http_proxy", "HTTP_PROXY", "no_proxy", "SSL_CERT_DIR", "CURL_CA_BUNDLE", "LC_CTYPE", "XDG_DATA_HOME", "XDG_RUNTIME_DIR"].map(|k| (k.to_string(), "x".to_string())));
        assert_eq!(more.len(), 8, "the rest of the documented allowlist");
        assert!(opencode_env(Vec::<(String, String)>::new()).is_empty());
    }
