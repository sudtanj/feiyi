// Goes into the existing `mod tests` of src/guard.rs (step 1). `use super::*;` and `fn deny(..)` are already there.
// ASSUMED signatures (plan section 2): pub(crate) fn path_forms(text: &str, cwd: &str, home: &str) -> Vec<String>,
// pub(crate) fn names_secret_path_in(text: &str, cwd: &str, home: &str, state: &str) -> bool.
// `names_secret_path`, `denied` and the Claude hook keep their behaviour (L6): the first tests pin that.

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("feiyi-guard-{tag}-{}", crate::util::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_antigravity_token_directory_is_a_secret_path() {
        let state = "/home/x/.paseo-lite";
        assert!(names_secret_path("cat /home/x/.gemini/antigravity-cli/token", state));
        assert!(names_secret_path("/home/x/.gemini/antigravity-cli", state));
        assert!(names_secret_path("ls /root/.gemini/antigravity-cli/", state));
        assert!(deny("Read", "file_path", "/home/x/.gemini/antigravity-cli/settings.json"));
        assert!(deny("Bash", "command", "cat ~/.gemini/antigravity-cli/token"));
        assert!(deny("Bash", "command", "cat $HOME/.gemini/antigravity-cli/token"));
    }

    #[test]
    fn names_that_only_resemble_the_token_directory_are_fine() {
        let state = "/home/x/.paseo-lite";
        for text in ["cat /home/x/.gemini-notes/a", "cat /home/x/project/antigravity-cli.md", "ls /home/x/.gemini", "cat /home/x/project/.gemini/other", "cat ~/.gemini-notes"] {
            assert!(!names_secret_path(text, state), "{text}");
        }
        assert!(!deny("Bash", "command", "cat antigravity-cli.md"));
    }

    #[test]
    fn the_existing_hook_and_opencode_answers_are_unchanged() {
        let state = "/home/x/.paseo-lite";
        for (text, want) in [
            ("cat /home/x/.ssh/id_rsa", true),
            ("cat /home/x/.codex/auth.json", true),
            ("cat /home/x/.claude/.credentials.json", true),
            ("cat /home/x/.local/share/opencode/auth.json", true),
            ("cat /home/x/.paseo-lite/claude-mcp.json", true),
            ("cat /home/x/project/README.md", false),
            ("cat ../x/.gemini/antigravity-cli/../antigravity-cli/token", true),
        ] {
            assert_eq!(names_secret_path(text, state), want, "{text}");
        }
    }

    #[test]
    fn path_forms_normalises_expands_and_joins() {
        let forms = path_forms("../.gemini/antigravity-cli/token", "/home/u/project", "/home/u");
        assert!(forms.iter().any(|f| f == "/home/u/.gemini/antigravity-cli/token"), "{forms:?}");
        let forms = path_forms("~/.gemini/antigravity-cli/x", "/home/u/project", "/home/u");
        assert!(forms.iter().any(|f| f == "/home/u/.gemini/antigravity-cli/x"), "{forms:?}");
        let forms = path_forms("$HOME/a/../b", "/p", "/home/u");
        assert!(forms.iter().any(|f| f == "/home/u/b"), "{forms:?}");
        let forms = path_forms("${HOME}/b", "/p", "/home/u");
        assert!(forms.iter().any(|f| f == "/home/u/b"), "{forms:?}");
        let forms = path_forms("sub/./file", "/p", "/home/u");
        assert!(forms.iter().any(|f| f == "/p/sub/file"), "{forms:?}");
        let forms = path_forms("/a/b/../../../../etc", "/p", "/h");
        assert!(forms.iter().any(|f| f == "/etc"), "`..` above the root stays at the root: {forms:?}");
        assert!(path_forms("", "/p", "/h").iter().all(|f| !f.is_empty()) || path_forms("", "/p", "/h").is_empty());
    }

    #[test]
    fn path_forms_follows_a_symlink_that_exists() {
        let root = tmp("sym");
        let target = root.join("secret-dir");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("f"), "x").unwrap();
        let proj = root.join("project");
        std::fs::create_dir_all(&proj).unwrap();
        std::os::unix::fs::symlink(&target, proj.join("link")).unwrap();
        let real = std::fs::canonicalize(target.join("f")).unwrap().to_string_lossy().into_owned();
        let forms = path_forms("link/f", &proj.to_string_lossy(), &root.to_string_lossy());
        assert!(forms.iter().any(|f| *f == real), "{forms:?} lacks {real}");
        assert!(path_forms("link/missing", &proj.to_string_lossy(), "/h").iter().all(|f| !f.is_empty()), "a path that does not exist still gets its lexical form");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn every_spelling_of_a_guarded_path_is_caught_and_the_same_names_in_a_project_are_not() {
        let root = tmp("spell");
        let home = root.to_string_lossy().into_owned();
        let gem = root.join(".gemini").join("antigravity-cli");
        let proj = root.join("project");
        std::fs::create_dir_all(&gem).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(gem.join("token"), "x").unwrap();
        std::os::unix::fs::symlink(gem.join("token"), proj.join("tokenlink")).unwrap();
        let cwd = proj.to_string_lossy().into_owned();
        let state = format!("{home}/.paseo-lite");
        for spelling in [
            format!("{home}/.gemini/antigravity-cli/token"),
            "~/.gemini/antigravity-cli/token".to_string(),
            "$HOME/.gemini/antigravity-cli/token".to_string(),
            "${HOME}/.gemini/antigravity-cli/token".to_string(),
            "../.gemini/antigravity-cli/token".to_string(),
            format!("{cwd}/../.gemini/antigravity-cli/./token"),
            format!("{home}//.gemini//antigravity-cli/token"),
            "tokenlink".to_string(),
            format!("{cwd}/tokenlink"),
            format!("cat {home}/.gemini/antigravity-cli/token"),
            format!("cp tokenlink /tmp/x && cat {cwd}/../.gemini/antigravity-cli/token"),
        ] {
            assert!(names_secret_path_in(&spelling, &cwd, &home, &state), "{spelling}");
        }
        for innocent in ["src/main.rs", "antigravity-cli/notes.md", ".gemini/other/token", "./.gemini-notes/a", "docs/antigravity-cli.md", "../project/src/lib.rs", "cat README.md"] {
            assert!(!names_secret_path_in(innocent, &cwd, &home, &state), "{innocent}: the same names under the project directory are fine");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn names_secret_path_in_still_catches_what_the_plain_guard_catches() {
        for text in ["cat /h/.ssh/id_rsa", "cat /h/.codex/auth.json", "cat /proc/1/environ", "cat /h/.paseo-lite/claude-mcp.json"] {
            assert!(names_secret_path_in(text, "/h/p", "/h", "/h/.paseo-lite"), "{text}");
        }
    }
