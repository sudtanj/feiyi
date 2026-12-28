// Goes into the existing `mod tests` of src/guard.rs (step 5). `use super::*;` and `fn deny(..)` are already there.
// Step 4 also makes `names_secret_path` and `reads_secret_env` pub(crate) for opencode_events.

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
