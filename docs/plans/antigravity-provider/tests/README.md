# Antigravity provider: test-first tests

Written before the code, on a VM with no cargo. Nothing here was compiled or run: each file was only parsed with `rustfmt --emit stdout`. CI is the first compile, so expect a round of fixes to types and names. The `.rs` files are not built from this folder.

Unit files are fragments for an existing `mod tests` or complete `mod tests` blocks for the new modules (see each file's first lines). They carry no `#[ignore]`: they cannot compile until the code they name exists, as with OpenCode. `e2e.rs` is one block for the end of `tests/e2e.rs`; every test in it has `#[ignore = "test-first"]`, which the engineer removes as the test passes. `fake_agy` keeps a plain `#[ignore]` (it is the fake's binary) and `antigravity_real_binary` stays ignored (hand run, needs `AGY_REAL_BIN`).

## Files

| File | Goes into | Tests |
|---|---|---|
| `antigravity_events.rs` | new `src/providers/antigravity_events.rs` | 38 |
| `antigravity.rs` | new `src/providers/antigravity.rs` | 16 |
| `proc.rs` | new `src/providers/proc.rs` (new helpers only) | 8 |
| `manager.rs` | `mod tests` of `src/manager.rs` (step 0b, 0b2, 4) | 7 |
| `config.rs` | `mod tests` of `src/config.rs` | 3 |
| `guard.rs` | `mod tests` of `src/guard.rs` | 7 |
| `mcp.rs` | `mod tests` of `src/mcp.rs` | 8 |
| `providers_mod.rs` | `mod tests` of `src/providers/mod.rs` | 4 |
| `usage.rs` | `mod tests` of `src/usage.rs` | 3 |
| `e2e.rs` | end of `tests/e2e.rs`, after `mod opencode_e2e`: `fake_agy` plus `mod antigravity_e2e` | 63 ignored tests, 1 hand-run, 1 fake |
| `opencode_slow_stop.rs` | inside `mod opencode_e2e` | 1 (B-1 for OpenCode) |

Unit total 94, e2e 64, OpenCode addition 1.

## How to paste

1. Unit blocks: step 0a lands `proc.rs` (paste `proc.rs`; the moved helpers keep the tests they have). Step 0b: paste `manager.rs` first test and its `old_*` copies; delete the `old_*` code and that test later. Steps 1 and 2 take `providers_mod.rs`, `config.rs`, `guard.rs`, `antigravity_events.rs`; step 3 `antigravity.rs`, `usage.rs`; step 5 `mcp.rs`.
2. e2e: paste `e2e.rs` after step 0 lands. Needed edits to the existing harness:
   - `Daemon::drop` and `stop_keep`-style cleanup: `start_with`'s `Drop` calls `reap_opencode_children(&self.dir)`; add `reap_agy_children(&self.dir)` next to it (the function is in the block).
   - `start_at`/`start` (not `start_with`): add `PASEO_ANTIGRAVITY_BIN=/nonexistent/agy` to the extra env they pass, so tests that never touch Antigravity cannot spawn a real `agy` from PATH. `start_agy` and the two tests that call `start_with` directly set their own value (one of them needs it unset).
   - `opencode_slow_stop.rs` needs one line in `opencode_e2e::serve` (stated in the file).
   - Helpers duplicated from `opencode_e2e` (`group_members`, `turn_frames`, `usage_cards` and others) live in `antigravity_e2e` because `opencode_e2e`'s are private. Hoist them to the top level when both blocks are in, if you like.
3. The fake: `fake_agy_script` writes a shell launcher that records argv, env, cwd, group id, niceness, OOM score and file limit, starts a `sleep` in the same group, and execs this test binary (`--exact fake_agy --ignored`) with the daemon's pipe on fd 3 (libtest's own stdout goes to /dev/null). `FAKE_AGY_SCENARIO` is a comma list of flags with `key=value` pairs: `text` (default behaviour), `permission`, `permission_secret`, `permission_external`, `perm_timeout`, `perm_reply_fails`, `exit_on_ask`, `tool_secret`, `cancel`, `hang`, `hang_marked`, `die` (`code=`), `drop`, `exit_once`, `bad_lines`, `max_tokens`/`refusal` (`stop=`), `load_err=<code>`, `load_replay`, `usage_in_replay`, `usage_restart` (`p2=lower|equal|higher`), `usage_reset_at=N`, `usage_none`, `usage_odd`, `auth_fail`, `auth_init`, `no_models`, `nohttp`, `noload`, `proto=N`, `version=X`, `version_garbage`, `allow_all_default`, `mode_stuck`, `two_sessions`, `stall`, `late`, `empty`, `slow_term`, `delay@<method>=<ms>`, `silent@<method>`. `delay@` and `silent@` fire once per test directory. A prompt containing `SLOW:<name>` waits for the file `agy-release-<name>`; one containing `HANG` hangs under `hang_marked`. Logs: `agy-requests` (every line the daemon sent, plus the fake's `{"out": ...}` markers, each with `t` in ms), `agy-spawns`, `agy-env-acp`, `agy-env-version`, `agy-cwds`, `saw`.
4. The harness reads `PASEO_ANTIGRAVITY_BIN` from `start_agy` and sets `PASEO_ANTIGRAVITY_TEST_TIMEOUTS=abort=2,perm=2,stage=2,stall=1`.

## ASSUMED (the engineer confirms or changes the call, keeping the behaviour)

- Every helper signature at the top of `antigravity_events.rs`, `antigravity.rs`, `proc.rs`, `manager.rs`, `guard.rs`, `mcp.rs`. The plan names the functions, not their types.
- `Sample::Step { model, counters }` is the ledger variant (from the OpenCode PR).
- Thinking tokens are booked as output; cache reads as `cached`. The plan lists four counters and the ledger has three. Change `STEP_TOKENS` in `e2e.rs` and the expected `Counters` in `antigravity_events.rs` if you decide otherwise.
- The usage rule uses `result.usage` or `result._meta.usage` with `input_tokens`, `output_tokens`, `thinking_tokens`, `cache_read_tokens`.
- `antigravity-usage.json` contains the last reading's numbers as decimal text; the test only checks it parses, is 0600 and holds that number.
- Timeline notice wording: "could not be restored" (lost session), "cut off" (max_tokens), "silent" (stall, also expected in the daemon log). Constants `NOTICE_*` at the top of `antigravity_e2e`.
- Pid file `antigravity.pid`, the leader's pid in decimal (`AGY_PID_FILE`).
- `agent_processes` has an `antigravity` object with `pid`, `rssMb`, `threads` and an idle field containing the word "idle".
- A `cancel_agent` response carries `agent.status`; the early-cancel test only asserts it is not `running`.
- `daemon_status` and `agent_processes` are the status tools used to look for leaked secrets; `debug_status` of the adapter is reached through them.
- The model card id is `antigravity:<model id>`; the agent's model is the option `value` (`flash`, `pro`).
- `PASEO_DEBUG_MCP=1` turns the debug MCP server on.
- `session/set_mode` is answered with `{currentModeId}`; the stuck-mode fake keeps `allow-all` there.
- An unparsable `--version` is `version_garbage` (text with no digits).
- The `max_active=2` no-restart case does not assert the one log line of S-4: its wording is not in the plan.

## AC to test

| AC | Unit (file::test) | E2E (`antigravity_e2e::`) |
|---|---|---|
| 1 | providers_mod::only_known_providers_are_supported | antigravity_is_listed_with_its_modes |
| 2 | providers_mod::antigravity_modes_and_default | antigravity_is_listed_with_its_modes |
| 3 | | antigravity_spawns_the_configured_binary_else_agy_from_path |
| 4 | antigravity::missing_binary_message_names_it_and_points_to_the_install_and_the_override | antigravity_missing_binary_fails_the_turn_and_others_still_work |
| 5 | config::antigravity_defaults, the_readme_lists_the_four_antigravity_variables_with_their_defaults, help_lists_the_antigravity_variables | |
| 6 | | antigravity_max_active_n_queues_the_n_plus_first_turn, antigravity_two_agents_one_process_route_by_session |
| 7 | | antigravity_version_gate (one `--version` for two turns) |
| 8 | antigravity_events::version_gate_compares_numbers_not_strings, version_ok_is_monotonic | antigravity_version_gate |
| 9 | antigravity_events::unparsable_versions_are_none_never_a_pass_or_a_panic | antigravity_version_gate (garbage text, `proto=2`) |
| 10 | antigravity::the_process_restarts_for_a_different_cwd_only_when_it_is_the_only_slot_and_idle | antigravity_turn_streams_text_reasoning_tools_and_usage, antigravity_two_cwds_restart_the_process |
| 11 | | antigravity_spawns_the_configured_binary_else_agy_from_path, antigravity_two_cwds_restart_the_process |
| 12 | antigravity::a_stage_that_never_answers_fails_naming_the_method | antigravity_stage_timeouts_fail_the_turn (initialize) |
| 13 | | antigravity_child_gets_agent_priority |
| 14 | antigravity::should_reap_boundaries | antigravity_idle_child_is_stopped_and_idle_zero_keeps_it |
| 15 | proc::* | antigravity_group_dies_on_{idle_reap,switch_to_claude,daemon_shutdown} (plain and behind a launcher), antigravity_pid_file_sweep_kills_a_leftover_group, antigravity_group_is_gone_before_the_next_cli_starts |
| 16 | antigravity::fail_all_answers_every_pending_request_and_empties_the_table | antigravity_exit_during_turn, antigravity_exit_once_recovers, antigravity_stdout_eof_is_treated_as_exit |
| 17 | mcp::antigravity_env_* (five) | antigravity_child_has_only_allowlisted_variables_and_the_log_has_no_secret, antigravity_env_passes_dbus_only_when_set, antigravity_version_gate (same keys for `--version`) |
| 18 | | antigravity_leaves_the_gemini_dir_untouched |
| 19 | antigravity_events::auth_errors_give_the_sign_in_text | antigravity_auth_failure_message |
| 20 | antigravity_events::redact_* (two) | antigravity_child_has_only_allowlisted_variables_and_the_log_has_no_secret, antigravity_exit_137_says_out_of_memory_and_hides_secrets |
| 21 | manager::the_antigravity_row | antigravity_takes_its_turn_in_the_one_cli_queue (claude, codex, antigravity) |
| 22 | manager::a_turn_for_another_cli_waits_while_any_row_is_stopping | antigravity_group_is_gone_before_the_next_cli_starts, antigravity_switch_waits_for_a_slow_stop |
| 23 | | antigravity_model_list_never_starts_agy_while_another_cli_is_active, antigravity_model_list_note_when_there_is_no_cache |
| 24 | antigravity_events::models_from_config_options_..., models_from_available_models_... | antigravity_turn_streams_text_reasoning_tools_and_usage |
| 25 | antigravity_events::a_bad_cache_is_ignored | antigravity_corrupt_model_cache_is_ignored_and_rebuilt |
| 26 | antigravity_events::absent_or_malformed_model_options_give_an_empty_list | antigravity_without_a_model_option_lists_nothing_and_runs_on_the_default |
| 27 | | antigravity_model_checks_and_set_model |
| 28 | antigravity_events::readback_compares_the_reported_mode, antigravity::the_modes_sent_to_agy, a_turn_keeps_the_mode_it_started_with | antigravity_set_mode_is_sent_after_new_and_load_and_read_back, antigravity_mode_change_mid_turn_applies_next_turn |
| 29 | antigravity::the_modes_sent_to_agy | antigravity_bypass_auto_allows_and_guard_still_rejects, antigravity_spawns_the_configured_binary_else_agy_from_path |
| 30 | | antigravity_turn_streams_text_reasoning_tools_and_usage |
| 31 | antigravity_events::session_gone_is_code_32002_only | antigravity_session_gone_starts_fresh_and_other_load_errors_fail |
| 32 | | antigravity_session_gone_starts_fresh_and_other_load_errors_fail |
| 33 | antigravity_events::message_and_thought_chunks_..., tool_calls_and_updates_..., tool_output_is_clipped_at_16_kib | antigravity_turn_streams_text_reasoning_tools_and_usage |
| 34 | antigravity_events::stop_reasons | antigravity_turn_streams_text_reasoning_tools_and_usage, antigravity_stop_reasons_max_tokens_and_refusal |
| 35 | antigravity_events::stop_reasons | antigravity_stop_reasons_max_tokens_and_refusal |
| 36 | | antigravity_cancel |
| 37 | | antigravity_cancel (second half) |
| 38 | antigravity::updates_apply_only_while_the_prompt_is_open | antigravity_two_agents_one_process_route_by_session |
| 39 | antigravity_events::missing_fields_are_skipped_not_fatal, parse_update_never_panics_on_random_shapes | antigravity_oversized_and_bad_lines_are_skipped |
| 40 | | antigravity_empty_turn_goes_through_the_retry_path |
| 41 | | antigravity_system_prompt_comes_first_in_a_new_session_only |
| 42 | antigravity_events::a_clean_request_is_asked_..., pick_option_* | antigravity_permission_allow_and_deny |
| 43 | | antigravity_permission_allow_and_deny |
| 44 | | antigravity_permission_timeout_cancels_the_turn, antigravity_exit_during_turn (pending prompt cleared) |
| 45 | antigravity_events::every_spelling_of_the_token_directory_..., a_symlink_into_the_token_directory_is_rejected; guard::* | antigravity_bypass_auto_allows_and_guard_still_rejects |
| 46 | antigravity_events::a_path_outside_the_project_..., is_external_path_cases | antigravity_bypass_tool_call_on_a_secret_cancels_and_fails_the_turn, antigravity_external_path_is_always_asked_outside_bypass |
| 47 | antigravity_events::the_first_reading_is_a_baseline_..., usage::antigravity_* | antigravity_turn_streams_text_reasoning_tools_and_usage, antigravity_usage_books_diffs_and_never_a_negative |
| 48 | antigravity_events::a_lower_reading_rebaselines_..., the_first_reading_after_a_load_or_process_start_is_a_baseline | antigravity_usage_baseline_after_restart_and_load, antigravity_usage_in_replay_is_ignored |
| 49 | antigravity_events::usage_of_reads_the_known_shapes_and_nothing_else | antigravity_missing_or_unrecognised_usage_books_nothing_and_does_not_fail |
| 50 | mcp::antigravity_mcp_servers_carries_the_bearer_header_in_the_frame | antigravity_zilong_header_goes_only_through_session_json |
| 51 | mcp::antigravity_mcp_servers_skips_without_a_key_a_url_or_the_capability | antigravity_zilong_header_goes_only_through_session_json (`nohttp`) |
| 52 | antigravity_events::redact_*, mcp::antigravity_mcp_servers_never_has_the_feiyi_debug_server | antigravity_zilong_header_goes_only_through_session_json |
| 53 | antigravity::exit_messages_say_out_of_memory_only_for_signal_9_or_code_137 | antigravity_exit_137_says_out_of_memory_and_hides_secrets |
| 54 | | antigravity_agent_processes_lists_the_pid |
| 55 | NOT TESTED: manual release gate (plan section 9) | |
| 56 | config::the_readme_lists_the_four_antigravity_variables_with_their_defaults (partial: needs a reviewer) | |
| 57 | | antigravity_cancel_during_initialize, antigravity_cancel_during_version_gate, antigravity_cancel_before_turn_started |
| 58 | antigravity::a_stage_that_never_answers_fails_naming_the_method | antigravity_stage_timeouts_fail_the_turn |
| 59 | antigravity_events::timeouts_parse_any_subset_and_survive_garbage | antigravity_permission_reply_failure_fails_the_turn_and_kills_the_group, antigravity_permission_timeout_cancels_the_turn |
| 60 | antigravity::updates_apply_only_while_the_prompt_is_open | antigravity_load_replay_is_not_shown, antigravity_late_notifications_after_turn_end_are_ignored |
| 61 | antigravity_events::stall_is_due_at_the_limit_once_per_silence | antigravity_stall_warns_without_killing |
| 62 | antigravity::a_line_of_exactly_the_cap_..., small_caps_..., the_reader_never_buffers_... | antigravity_oversized_and_bad_lines_are_skipped |
| 63 | antigravity::a_hung_prompt_kills_the_group_only_when_it_is_the_only_turn | antigravity_hung_cancel_frees_the_slot, antigravity_hung_cancel_keeps_the_group_while_another_turn_runs |
| 64 | manager::after_a_switch_that_starts_a_kill_the_same_pass_starts_nothing, at_most_one_cli_runs_... | antigravity_switch_waits_for_a_slow_stop, `opencode_switch_waits_for_a_slow_stop` (opencode_slow_stop.rs); Codex: see gaps |

Also: `antigravity_events::tool_detail_by_kind`, `antigravity::ids_increase_...`, `manager::table_equals_the_old_chains_for_claude_codex_and_opencode` (step 0 equivalence), `manager::antigravity_modes_map_to_their_equivalents`, `antigravity_unicode_spaces_and_hash_in_a_directory_arrive_intact` (edge cases: inputs), `antigravity_real_binary` (hand run).

## Plan section 14 invariants

1: manager::at_most_one_cli_runs_and_a_stopping_one_blocks_the_rest_for_any_sequence. 2: usage books and ledger loops in `antigravity_events`. 4: redact_holds_for_random_text_and_positions. 5: a_pick_is_one_of_the_requests_option_ids_for_random_option_lists. 6: guard::every_spelling_of_a_guarded_path_is_caught_.... 7: version_ok_is_monotonic. 8: antigravity::ids_increase_and_a_response_is_delivered_at_most_once. 10: parse_update_never_panics_on_random_shapes, the_reader_never_buffers_more_than_the_cap_.... 12: mcp::antigravity_env_is_always_a_subset_.... 13: should_reap_boundaries (no RSS input exists in the signature). 14: antigravity_cancel_during_initialize (no `session/new` or `session/prompt` after the cancel). 15: updates_apply_only_while_the_prompt_is_open. 16: set_mode_is_sent_after_new_and_load_and_read_back (order check). 17: antigravity_external_path_is_always_asked_outside_bypass. 18: the bounded reader tests. 19: manager::after_a_switch_.... 20: not asserted as a loop: every e2e turn test ends in one terminal event, and `antigravity_cancel_before_turn_started` pins the early case.

## Gaps

- AC 55 (RSS gate) and the real-binary items of plan section 12 are manual.
- AC 56 is checked for the variables and a few phrases; a person reads the README.
- Invariants 3, 9 and 11 (TurnStarted always followed by one terminal event, state empty after `on_exit`, a notification for a session with no turn changes nothing) are checked only through e2e outcomes, not by a loop over the adapter.
- Step 0c (Codex `is_stopping`, `CliStopped{codex}`) has no test here: it needs `codex.rs` internals. Add the unit test of the flag set and cleared when the code exists, and a lingering-Codex fake e2e next to `antigravity_switch_waits_for_a_slow_stop`.
- `antigravity_takes_its_turn_in_the_one_cli_queue` covers three CLIs. The fourth (OpenCode) needs `fake_opencode`, which is private to `mod opencode_e2e`; add an OpenCode job there.
- The S-4 log line, the daemon-log wording of the stall warning beyond the word "silent", and the debug-level log of bad lines are not asserted.
- The 10 minute defaults (permission, stall) and the 30 s stage default are covered only through `Timeouts::parse` and the shortened e2e values.
- `agy` honouring a session `cwd` (plan section 12, item 13) cannot be shown with a fake.
- A permission request that arrives while another is pending in the same session is not exercised.
- Run time: about 64 daemon starts; the slowest tests wait 5 to 8 s (`cancel_during_initialize`, `stall`, `stage_timeouts` runs five daemons). Check `--test-threads=4` stays under the CI limit.
- Nothing was compiled. Likely fix-ups: `Reading`, `Update`, `Verdict`, `Stop`, `Readback` need `Debug`; the `Cli::stub`, `cli_rows_for_tests` and `row` helpers must exist in `manager.rs` test code; `Cli` needs a `handle` field readable from the test.
