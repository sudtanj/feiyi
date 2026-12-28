// Goes into the existing `mod tests` of src/mcp.rs (step 5). `use super::*;` and `fn debug(..)` are already there.
// ASSUMED signatures (plan section 2 writes `antigravity_env(vars, passthrough)` without saying whether the passthrough
// list is an argument; here it is a constant inside, so the call takes the variables only):
//   antigravity_env(vars: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)>
//   antigravity_mcp_servers(cfg: &Config, http_mcp: bool) -> Option<Value>   (the `mcpServers` array; None = skip and log)
// The builder must not derive Debug for the type holding the bearer header (S5): that is a review item, not a test.

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn antigravity_env_allowlist_and_the_literal_true() {
        let env = antigravity_env(vars(&[
            ("PATH", "/bin"), ("HOME", "/h"), ("LANG", "C"), ("LC_ALL", "C"), ("LC_TIME", "C"), ("TERM", "xterm"), ("TMPDIR", "/t"), ("USER", "u"), ("SHELL", "/bin/sh"),
            ("XDG_CONFIG_HOME", "/c"), ("XDG_RUNTIME_DIR", "/r"), ("HTTP_PROXY", "p"), ("HTTPS_PROXY", "p"), ("NO_PROXY", "n"), ("http_proxy", "p"), ("https_proxy", "p"), ("no_proxy", "n"),
            ("SSL_CERT_FILE", "f"), ("SSL_CERT_DIR", "d"), ("NODE_EXTRA_CA_CERTS", "x"), ("CURL_CA_BUNDLE", "y"), ("GH_TOKEN", "g"),
        ]));
        assert_eq!(env.len(), 22 + 1, "every allowlisted name passes, plus AGY_CLI_DISABLE_AUTO_UPDATE");
        assert_eq!(get(&env, "AGY_CLI_DISABLE_AUTO_UPDATE"), Some("true"), "the literal true, not 1");
        assert_eq!(get(&env, "GH_TOKEN"), Some("g"));
    }

    #[test]
    fn antigravity_env_drops_everything_else() {
        let env = antigravity_env(vars(&[
            ("PASEO_PASSWORD", "x"), ("PASEO_ZILONG_API_KEY", "x"), ("PASEO_LITE_MCP_TOKEN", "x"), ("PASEO_MCP_TOKEN_1", "x"), ("ANTHROPIC_API_KEY", "x"), ("OPENAI_API_KEY", "x"), ("CODEX_API_KEY", "x"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "x"), ("FEIYI_BACKUP_PASSPHRASE", "x"), ("AWS_SECRET_ACCESS_KEY", "x"), ("RANDOM", "x"), ("OPENCODE_SERVER_PASSWORD", "x"), ("path", "x"),
        ]));
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["AGY_CLI_DISABLE_AUTO_UPDATE"], "{keys:?}");
    }

    #[test]
    fn antigravity_env_passes_the_four_names_only_when_they_are_set() {
        let none = antigravity_env(vars(&[("PATH", "/bin")]));
        for name in ["AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "GEMINI_API_KEY", "AGY_ADC_AUTH", "DBUS_SESSION_BUS_ADDRESS"] {
            assert_eq!(get(&none, name), None, "{name} is absent when the daemon does not have it");
        }
        let all = antigravity_env(vars(&[("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1"), ("GEMINI_API_KEY", "k"), ("AGY_ADC_AUTH", "a"), ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1/bus")]));
        assert_eq!(get(&all, "AGY_CLI_FORCE_FILE_TOKEN_STORAGE"), Some("1"));
        assert_eq!(get(&all, "GEMINI_API_KEY"), Some("k"));
        assert_eq!(get(&all, "AGY_ADC_AUTH"), Some("a"));
        assert_eq!(get(&all, "DBUS_SESSION_BUS_ADDRESS"), Some("unix:path=/run/user/1/bus"));
        let empty = antigravity_env(vars(&[("GEMINI_API_KEY", "")]));
        assert!(get(&empty, "GEMINI_API_KEY").map_or(true, |v| v.is_empty()), "an empty value is not invented");
    }

    #[test]
    fn antigravity_env_always_forces_the_update_switch_even_against_the_daemons_own_value() {
        let env = antigravity_env(vars(&[("AGY_CLI_DISABLE_AUTO_UPDATE", "false")]));
        assert_eq!(env.iter().filter(|(k, _)| k == "AGY_CLI_DISABLE_AUTO_UPDATE").count(), 1);
        assert_eq!(get(&env, "AGY_CLI_DISABLE_AUTO_UPDATE"), Some("true"));
    }

    #[test]
    fn antigravity_env_is_always_a_subset_of_the_allowlist_plus_the_named_variables() {
        let names = ["PATH", "HOME", "LC_X", "XDG_Y", "GH_TOKEN", "GEMINI_API_KEY", "AGY_ADC_AUTH", "DBUS_SESSION_BUS_ADDRESS", "AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "AGY_CLI_DISABLE_AUTO_UPDATE", "PASEO_X", "ANTHROPIC_API_KEY", "FOO", "lc_x", "XDG", "PATHX"];
        let mut s = 0xabcdefu64;
        for _ in 0..500 {
            let mut input = Vec::new();
            for _ in 0..(s % 9) {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                input.push((names[(s % names.len() as u64) as usize].to_string(), "v".to_string()));
            }
            for (k, v) in antigravity_env(input) {
                let ok = ["PATH", "HOME", "LANG", "TERM", "TMPDIR", "USER", "SHELL", "GH_TOKEN", "GEMINI_API_KEY", "AGY_ADC_AUTH", "DBUS_SESSION_BUS_ADDRESS", "AGY_CLI_FORCE_FILE_TOKEN_STORAGE"].contains(&k.as_str()) || k.starts_with("LC_") || k.starts_with("XDG_") || k == "AGY_CLI_DISABLE_AUTO_UPDATE";
                assert!(ok, "{k} leaked");
                if k == "AGY_CLI_DISABLE_AUTO_UPDATE" {
                    assert_eq!(v, "true");
                }
            }
        }
    }

    fn agy_cfg() -> Config {
        let mut cfg = Config::load(&[]);
        cfg.zilong_mcp_url = None;
        cfg.zilong_api_key = None;
        cfg.debug_mcp = None;
        cfg
    }

    #[test]
    fn antigravity_mcp_servers_carries_the_bearer_header_in_the_frame() {
        let mut cfg = agy_cfg();
        cfg.zilong_mcp_url = Some("http://pi:20128/mcp".into());
        cfg.zilong_api_key = Some("sk-secret-dummy".into());
        let servers = antigravity_mcp_servers(&cfg, true).expect("zilong-router with a key and the capability");
        assert_eq!(servers, json!([{ "type": "http", "name": "zilong-router", "url": "http://pi:20128/mcp", "headers": [{ "name": "Authorization", "value": "Bearer sk-secret-dummy" }] }]));
    }

    #[test]
    fn antigravity_mcp_servers_skips_without_a_key_a_url_or_the_capability() {
        let mut cfg = agy_cfg();
        cfg.zilong_mcp_url = Some("http://pi:20128/mcp".into());
        assert!(antigravity_mcp_servers(&cfg, true).is_none(), "no key");
        cfg.zilong_api_key = Some(String::new());
        assert!(antigravity_mcp_servers(&cfg, true).is_none(), "an empty key");
        cfg.zilong_api_key = Some("k".into());
        assert!(antigravity_mcp_servers(&cfg, false).is_none(), "initialize did not advertise HTTP MCP");
        cfg.zilong_mcp_url = None;
        assert!(antigravity_mcp_servers(&cfg, true).is_none(), "no url");
    }

    #[test]
    fn antigravity_mcp_servers_never_has_the_feiyi_debug_server() {
        let mut cfg = agy_cfg();
        cfg.zilong_mcp_url = Some("http://pi:20128/mcp".into());
        cfg.zilong_api_key = Some("k".into());
        for debug_on in [false, true] {
            cfg.debug_mcp = debug_on.then(|| debug("http://127.0.0.1:6768/mcp"));
            let text = antigravity_mcp_servers(&cfg, true).unwrap().to_string();
            assert!(!text.contains("\"feiyi\"") && !text.contains("t0ken") && !text.contains("6768"), "debug_mcp={debug_on}: {text}");
        }
        cfg.zilong_mcp_url = None;
        assert!(antigravity_mcp_servers(&cfg, true).is_none(), "the debug server alone does not make a list");
    }
