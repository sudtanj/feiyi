# Antigravity provider: tests

The test-first fragments in this folder were pasted into the tree and made green. The tests that run are in `src/` (`mod tests` of each file) and `tests/e2e.rs` (`fake_agy` and `mod antigravity_e2e`). The `.rs` files here are the original drafts and are not built; where they differ from the tree, the tree wins.

Status at head 0e304d7 (it added assertions to existing tests only: `if` before `cd` in `guard::cd_behind_a_shell_keyword_is_tracked`, quoted or newline-separated Bearer values and a form-encoded refresh token in the redact tests; no new test names), CI run 52422223550 (640 unit passed, same names as 52420429129). Earlier: head 38ba064, CI run 52420429129 (jobs `unit` and `integration` on Linux, both green). Counts below are from run 52415972313 (head 1b0d3cd); the later run has 640 unit tests passed (+4: a_feiyi_worktree_is_not_a_secret_path, cd_behind_a_shell_keyword_is_tracked, too_many_words_fail_closed, secret_in_fails_closed_past_the_word_budget_of_a_whole_call), 222 integration passed, 4 ignored, and the warm-adoption test was renamed:

- unit job: 636 passed, 0 failed, 117 of them with antigravity in their name (`providers::antigravity` 35, `providers::antigravity_events` 62, plus config, guard, manager, mcp, usage, rpc, providers).
- integration job: 222 passed, 0 failed, 4 ignored. 64 are `antigravity_e2e::`; the ignored ones are `antigravity_real_binary` (hand run, needs `AGY_REAL_BIN`), `fake_agy`, `fake_opencode_server` (both are fake binaries) and `opencode_real_binary`.

## The fake agent

`fake_agy_script` writes a shell launcher that records argv, env, cwd, group id, niceness, OOM score and file limit, starts a `sleep` in the same group, and execs this test binary (`--exact fake_agy --ignored`) with the daemon's pipe on fd 3. `FAKE_AGY_SCENARIO` is a comma list of flags with `key=value` pairs: `text` (default), `permission`, `permission_secret`, `permission_external`, `perm_timeout`, `perm_reply_fails`, `exit_on_ask`, `tool_secret`, `cancel`, `hang`, `hang_marked`, `die` (`code=`), `drop`, `exit_once`, `bad_lines`, `max_tokens`/`refusal` (`stop=`), `load_err=<code>`, `load_replay`, `usage_in_replay`, `usage_restart` (`p2=lower|equal|higher`), `usage_reset_at=N`, `usage_none`, `usage_odd`, `auth_fail`, `auth_init`, `no_models`, `nohttp`, `noload`, `proto=N`, `version=X`, `version_garbage`, `allow_all_default`, `mode_stuck`, `two_sessions`, `stall`, `late`, `empty`, `slow_term`, `delay@<method>=<ms>`, `silent@<method>`. A prompt containing `SLOW:<name>` waits for the file `agy-release-<name>`; one containing `HANG` hangs under `hang_marked`. Logs: `agy-requests`, `agy-spawns`, `agy-env-acp`, `agy-env-version`, `agy-cwds`, `saw`. The harness sets `PASEO_ANTIGRAVITY_TEST_TIMEOUTS=abort=2,perm=2,stage=2,stall=1`.

## Calls made while making the tests pass

| Adjustment | Effect on the criterion | Judgement |
|---|---|---|
| The system prompt comes first, so exact prompt equality became `ends_with` | AC 30 and 41 still assert the user text is last and, for AC 41, that the system text is before it in the first prompt and absent from the second (`antigravity_system_prompt_comes_first_in_a_new_session_only`) | Not weakened |
| `files_containing` skips `claude-mcp.json` | AC 50 scans the state tree for the zilong key. `claude-mcp.json` is the Claude config the daemon writes at start for any provider (`src/mcp.rs:115`), so the key is there by design. Antigravity writes nothing else holding it | Not weakened for what the Antigravity path writes. It cannot see a regression where the Antigravity path wrote the key into that one file. The guard rejects the file for agy tool calls (`guard::blocks_secret_files_and_env_reads`) |
| The set_mode order test ignores `session/set_model` | AC 28 order is new/load, set_mode, prompt. `set_model` is not part of it | Not weakened |
| The pid-file sweep test writes `<pid> <starttime>` | AC 15 sweep. The format is the daemon's own, and the start time guards against pid reuse | Not weakened (stronger than the draft) |
| `permission_reply_failure` waits 700 ms before answering | Timing only. All assertions kept: turn failed with the text, group killed, next turn starts a new process | Not weakened |
| `bad_lines` discards an over-8 MiB line | AC 62 and 39 as written: the fake sends a 9 MiB line, valid lines after it parse, the log holds its length only | Not weakened |
| `opencode_slow_stop.rs` not added | The OpenCode B-1 test exists anyway as `opencode_e2e::opencode_switch_waits_for_a_slow_stop` (commit 3dab330) | Covered |

## AC to test

Every name below ran and passed in the two CI jobs above (checked by grepping the job logs). Unit names are `module::tests::name` under `src/`; e2e names are `antigravity_e2e::` in `tests/e2e.rs`.

| AC | Unit | E2E |
|---|---|---|
| 1 | providers::tests::only_known_providers_are_supported | antigravity_is_listed_with_its_modes |
| 2 | providers::tests::antigravity_modes_and_default | antigravity_is_listed_with_its_modes |
| 3 | | antigravity_spawns_the_configured_binary_else_agy_from_path |
| 4 | antigravity::missing_binary_message_names_it_and_points_to_the_install_and_the_override, a_missing_binary_fails_the_turn_once_with_the_install_text | antigravity_missing_binary_fails_the_turn_and_others_still_work |
| 5 | config::antigravity_defaults, the_readme_lists_the_four_antigravity_variables_with_their_defaults, help_lists_the_antigravity_variables | |
| 6 | | antigravity_max_active_n_queues_the_n_plus_first_turn, antigravity_two_agents_one_process_route_by_session |
| 7 | | antigravity_version_gate |
| 8 | antigravity_events::version_gate_compares_numbers_not_strings, version_ok_is_monotonic, versions_with_suffixes_and_huge_numbers; antigravity::the_version_gate_refuses_old_builds_naming_both_versions_and_passes_the_rest | antigravity_version_gate |
| 9 | antigravity_events::unparsable_versions_are_none_never_a_pass_or_a_panic | antigravity_version_gate (garbage text, `proto=2`) |
| 10 | antigravity::the_process_restarts_for_a_different_cwd_only_when_it_is_the_only_slot_and_idle | antigravity_turn_streams_text_reasoning_tools_and_usage, antigravity_two_cwds_restart_the_process |
| 11 | | antigravity_spawns_the_configured_binary_else_agy_from_path, antigravity_two_cwds_restart_the_process |
| 12 | antigravity::a_stage_that_never_answers_fails_naming_the_method | antigravity_stage_timeouts_fail_the_turn |
| 13 | | antigravity_child_gets_agent_priority |
| 14 | antigravity::should_reap_boundaries, a_warm_process_is_replaced_by_the_first_turn_and_its_cwd_is_never_rewritten (AC 10, 14 and keep-warm), reap_leaves_a_busy_process_alone_and_a_stall_warns_once, an_idle_reap_claims_the_kill_and_marks_the_process_stopping_in_one_step | antigravity_idle_child_is_stopped_and_idle_zero_keeps_it |
| 15 | providers::proc::tests::* (13); antigravity::the_pid_file_is_private_and_an_older_exit_leaves_a_newer_ones_file | antigravity_group_dies_on_idle_reap, _on_switch_to_claude, _on_daemon_shutdown (each plain and `_behind_a_launcher`), antigravity_pid_file_sweep_kills_a_leftover_group, antigravity_group_is_gone_before_the_next_cli_starts |
| 16 | antigravity::fail_all_answers_every_pending_request_and_empties_the_table, exit_fails_only_the_turns_with_a_prompt_out_and_empties_the_session_state | antigravity_exit_during_turn, antigravity_exit_once_recovers, antigravity_stdout_eof_is_treated_as_exit |
| 17 | mcp::antigravity_env_allowlist_and_the_literal_true, _always_forces_the_update_switch_even_against_the_daemons_own_value, _drops_everything_else, _is_always_a_subset_of_the_allowlist_plus_the_named_variables, _passes_the_four_names_only_when_they_are_set | antigravity_child_has_only_allowlisted_variables_and_the_log_has_no_secret, antigravity_env_passes_dbus_only_when_set, antigravity_version_gate |
| 18 | | antigravity_leaves_the_gemini_dir_untouched |
| 19 | antigravity_events::auth_errors_give_the_sign_in_text | antigravity_auth_failure_message |
| 20 | antigravity_events::redact_removes_every_occurrence_of_a_secret_and_any_bearer_value, redact_handles_overlapping_repeated_and_empty_secrets, redact_holds_for_random_text_and_positions, redact_masks_google_tokens_and_refresh_token_values (`redact_tokens`: AIza + 35, ya29. + 20, refresh_token value of 16 or more), acp_error_uses_the_message_only_and_never_data; antigravity::status_has_no_secret | antigravity_child_has_only_allowlisted_variables_and_the_log_has_no_secret, antigravity_exit_137_says_out_of_memory_and_hides_secrets, antigravity_timeline_never_shows_the_api_key (timeline redaction fix) |
| 21 | manager::the_antigravity_row, a_stopped_antigravity_cli_wakes_the_queue_without_naming_an_agent, at_most_one_cli_runs_and_a_stopping_one_blocks_the_rest_for_any_sequence (now four rows) | antigravity_takes_its_turn_in_the_one_cli_queue (claude, antigravity, codex) |
| 22 | manager::a_turn_for_another_cli_waits_while_any_row_is_stopping (`waits_for_stop`), a_turn_waits_for_a_dying_group_of_another_cli_and_of_its_own | antigravity_group_is_gone_before_the_next_cli_starts, antigravity_switch_waits_for_a_slow_stop |
| 23 | | antigravity_model_list_never_starts_agy_while_another_cli_is_active, antigravity_model_list_note_when_there_is_no_cache |
| 24 | antigravity_events::models_from_config_options_mark_the_current_value_as_default, models_from_available_models_and_the_first_is_default_without_a_current, a_huge_model_list_is_capped_and_labels_fall_back_to_the_id | antigravity_turn_streams_text_reasoning_tools_and_usage |
| 25 | antigravity_events::a_bad_cache_is_ignored | antigravity_corrupt_model_cache_is_ignored_and_rebuilt |
| 26 | antigravity_events::absent_or_malformed_model_options_give_an_empty_list | antigravity_without_a_model_option_lists_nothing_and_runs_on_the_default |
| 27 | | antigravity_model_checks_and_set_model |
| 28 | antigravity_events::readback_compares_the_reported_mode, mode_updates_feed_the_read_back_and_the_rest_is_ignored; antigravity::the_modes_sent_to_agy, a_turn_keeps_the_mode_it_started_with | antigravity_set_mode_is_sent_after_new_and_load_and_read_back, antigravity_mode_change_mid_turn_applies_next_turn |
| 29 | antigravity::the_modes_sent_to_agy; antigravity_events::a_clean_request_is_asked_outside_bypass_and_allowed_in_bypass | antigravity_bypass_auto_allows_and_guard_still_rejects, antigravity_spawns_the_configured_binary_else_agy_from_path |
| 30 | | antigravity_turn_streams_text_reasoning_tools_and_usage |
| 31 | antigravity_events::session_gone_is_code_32002_only | antigravity_session_gone_starts_fresh_and_other_load_errors_fail |
| 32 | | antigravity_session_gone_starts_fresh_and_other_load_errors_fail |
| 33 | antigravity_events::message_and_thought_chunks_carry_only_the_new_text, tool_calls_and_updates_share_a_call_id_and_move_to_completed_or_failed, tool_output_is_clipped_at_16_kib, a_failed_tool_update_carries_its_output_as_the_error | antigravity_turn_streams_text_reasoning_tools_and_usage |
| 34 | antigravity_events::stop_reasons; antigravity::a_turn_ends_once_and_a_replaced_turn_is_not_ended_by_the_old_one | antigravity_turn_streams_text_reasoning_tools_and_usage, antigravity_stop_reasons_max_tokens_and_refusal |
| 35 | antigravity_events::stop_reasons | antigravity_stop_reasons_max_tokens_and_refusal |
| 36 | antigravity::a_cancel_before_the_prompt_abandons_the_stage_and_nothing_is_written | antigravity_cancel |
| 37 | | antigravity_cancel (second half) |
| 38 | antigravity::updates_apply_only_while_the_prompt_is_open, only_updates_of_an_open_prompt_reach_the_timeline_and_a_tool_update_keeps_the_row_name | antigravity_two_agents_one_process_route_by_session |
| 39 | antigravity_events::missing_fields_are_skipped_not_fatal, parse_update_never_panics_on_random_shapes | antigravity_oversized_and_bad_lines_are_skipped |
| 40 | | antigravity_empty_turn_goes_through_the_retry_path |
| 41 | | antigravity_system_prompt_comes_first_in_a_new_session_only |
| 42 | antigravity_events::a_clean_request_is_asked_outside_bypass_and_allowed_in_bypass, the_permission_prompt_has_the_shape_the_app_knows, pick_option_never_returns_an_always_kind, a_pick_is_one_of_the_requests_option_ids_for_random_option_lists, a_request_without_a_tool_call_is_asked_not_a_panic | antigravity_permission_allow_and_deny |
| 43 | | antigravity_permission_allow_and_deny |
| 44 | | antigravity_permission_timeout_cancels_the_turn, antigravity_exit_during_turn |
| 45 | antigravity_events::every_spelling_of_the_token_directory_is_rejected_in_every_mode, a_symlink_into_the_token_directory_is_rejected, a_secret_under_any_key_or_nesting_is_rejected (key walk), a_secret_spelled_word_by_word_is_caught (word-by-word paths), a_secret_command_or_path_is_rejected_whatever_else_it_says, a_state_dir_file_is_rejected_and_roles_are_not, a_long_body_naming_a_secret_path_is_still_rejected, a_long_file_body_in_bypass_is_allowed, the_env_check_runs_only_on_command_like_strings, names_that_only_look_like_the_token_directory_are_fine, an_input_over_the_bounds_is_rejected_not_skipped, secret_in_fails_closed_past_the_word_budget_of_a_whole_call (20_000-word budget, fail closed); guard::too_many_words_fail_closed, cd_behind_a_shell_keyword_is_tracked (leading then/do/{/sudo before cd), a_feiyi_worktree_is_not_a_secret_path (`/worktrees/` allowed under the state dir), the_antigravity_and_google_keys_are_secret_variables (secret vars), the_antigravity_token_directory_is_a_secret_path, the_secret_path_compare_ignores_case_only_where_asked (macOS folding), every_spelling_of_a_guarded_path_is_caught_and_the_same_names_in_a_project_are_not, a_cd_into_the_token_parent_is_followed_and_a_relative_word_in_the_home_directory_is_caught, names_secret_path_in_still_catches_what_the_plain_guard_catches | antigravity_bypass_auto_allows_and_guard_still_rejects |
| 46 | antigravity_events::a_path_outside_the_project_is_asked_outside_bypass_never_allowed; antigravity::a_tool_call_that_names_the_token_directory_stops_the_turn | antigravity_bypass_tool_call_on_a_secret_cancels_and_fails_the_turn, antigravity_external_path_is_always_asked_outside_bypass |
| 47 | antigravity_events::the_first_reading_is_a_baseline_and_rising_readings_book_the_diff, booked_amounts_are_never_negative_and_add_up_to_last_minus_baseline_when_readings_only_rise, huge_and_negative_counters_never_panic_or_go_negative, sessions_are_booked_independently, the_book_stays_bounded, usage_counters_survive_a_save_and_a_load; usage::antigravity_books_tokens_at_cost_zero_under_its_own_provider, antigravity_leaves_other_providers_totals_alone | antigravity_turn_streams_text_reasoning_tools_and_usage, antigravity_usage_books_diffs_and_never_a_negative |
| 48 | antigravity_events::a_lower_reading_rebaselines_and_books_nothing, the_first_reading_after_a_load_or_process_start_is_a_baseline | antigravity_usage_baseline_after_restart_and_load, antigravity_usage_in_replay_is_ignored |
| 49 | antigravity_events::usage_of_reads_the_known_shapes_and_nothing_else, a_corrupt_usage_file_gives_an_empty_book | antigravity_missing_or_unrecognised_usage_books_nothing_and_does_not_fail |
| 50 | mcp::antigravity_mcp_servers_carries_the_bearer_header_in_the_frame | antigravity_zilong_header_goes_only_through_session_json |
| 51 | mcp::antigravity_mcp_servers_skips_without_a_key_a_url_or_the_capability | antigravity_zilong_header_goes_only_through_session_json (`nohttp`) |
| 52 | antigravity_events::redact_masks_google_tokens_and_refresh_token_values, redact_removes_every_occurrence_of_a_secret_and_any_bearer_value; mcp::antigravity_mcp_servers_never_has_the_feiyi_debug_server | antigravity_zilong_header_goes_only_through_session_json |
| 53 | antigravity::exit_messages_say_out_of_memory_only_for_signal_9_or_code_137 | antigravity_exit_137_says_out_of_memory_and_hides_secrets |
| 54 | antigravity::a_fresh_adapter_is_idle_and_reports_its_fields; mcp_server::the_opencode_server_gets_proc_details (shared shape) | antigravity_agent_processes_lists_the_pid |
| 55 | NOT TESTED: manual release gate (plan section 9, `release-gate.md`). Needs a real `agy` on a 1 GB box | |
| 56 | config::the_readme_lists_the_four_antigravity_variables_with_their_defaults (variables only; a person reads the rest) | |
| 57 | antigravity::a_cancel_before_the_prompt_abandons_the_stage_and_nothing_is_written | antigravity_cancel_during_initialize, antigravity_cancel_during_version_gate, antigravity_cancel_before_turn_started |
| 58 | antigravity::a_stage_that_never_answers_fails_naming_the_method | antigravity_stage_timeouts_fail_the_turn |
| 59 | antigravity_events::timeouts_parse_any_subset_and_survive_garbage, timeouts_ignore_zero_and_cap_huge_values | antigravity_permission_reply_failure_fails_the_turn_and_kills_the_group, antigravity_permission_timeout_cancels_the_turn |
| 60 | antigravity::updates_apply_only_while_the_prompt_is_open | antigravity_load_replay_is_not_shown, antigravity_late_notifications_after_turn_end_are_ignored |
| 61 | antigravity_events::stall_is_due_at_the_limit_once_per_silence; antigravity::reap_leaves_a_busy_process_alone_and_a_stall_warns_once | antigravity_stall_warns_without_killing |
| 62 | antigravity::a_line_of_exactly_the_cap_is_kept_and_one_byte_more_is_discarded, small_caps_for_the_other_shapes, the_reader_never_buffers_more_than_the_cap_and_always_reaches_the_next_line, the_bounded_reader_survives_a_line_over_the_cap_inside_a_larger_stream | antigravity_oversized_and_bad_lines_are_skipped |
| 63 | antigravity::a_hung_prompt_kills_the_group_only_when_it_is_the_only_turn, abort_only_ends_the_turn_when_another_turn_runs_and_marks_the_group_for_later | antigravity_hung_cancel_frees_the_slot, antigravity_hung_cancel_keeps_the_group_while_another_turn_runs |
| 64 | manager::after_a_switch_that_starts_a_kill_the_same_pass_starts_nothing, a_turn_for_another_cli_waits_while_any_row_is_stopping, a_stopping_codex_holds_back_opencode_until_cli_stopped; codex::a_kill_sets_stopping_until_the_child_is_reaped_then_reports_cli_stopped, a_second_generation_killed_before_the_first_is_reaped_keeps_stopping_until_both_are_gone | antigravity_switch_waits_for_a_slow_stop, opencode_e2e::opencode_switch_waits_for_a_slow_stop, opencode_slow_to_die_holds_claude_back, opencode_slow_to_die_holds_codex_back |

Fix-commit tests (all passed in CI): `antigravity::a_block_after_the_restart_wait_starts_nothing_and_warm_up_checks_first` (blocked re-check under the spawn lock), `an_idle_reap_claims_the_kill_and_marks_the_process_stopping_in_one_step` (idle reap), `the_pid_file_is_private_and_an_older_exit_leaves_a_newer_ones_file` (pid file 0600 and removal under the lock), `keep_warm_starts_in_a_private_directory_under_the_state_dir` and `a_warm_process_is_replaced_by_the_first_turn_and_its_cwd_is_never_rewritten` (keep-warm is never adopted; the first turn restarts it in the project directory; replaces the removed `a_warm_process_is_adopted_by_the_first_turn_instead_of_restarted`), `manager::...waits_for_stop` (`a_turn_waits_for_a_dying_group_of_another_cli_and_of_its_own`), `antigravity_events::redact_masks_google_tokens_and_refresh_token_values` (`redact_tokens`).

ACs with no automated test: 55 (manual), the real-binary items of the release gate, and the prose half of 56.

## Invariants (plan section 14)

1: manager::at_most_one_cli_runs_and_a_stopping_one_blocks_the_rest_for_any_sequence (claude, codex, opencode, antigravity). 2: the usage book loops in `antigravity_events`. 4: redact_holds_for_random_text_and_positions. 5: a_pick_is_one_of_the_requests_option_ids_for_random_option_lists. 6: guard::every_spelling_of_a_guarded_path_is_caught_.... 7: version_ok_is_monotonic. 8: antigravity::ids_increase_and_a_response_is_delivered_at_most_once. 10, 18: parse_update_never_panics_on_random_shapes, the_reader_never_buffers_more_than_the_cap_.... 12: mcp::antigravity_env_is_always_a_subset_.... 13: should_reap_boundaries. 14: antigravity_cancel_during_initialize. 15: updates_apply_only_while_the_prompt_is_open. 16: antigravity_set_mode_is_sent_after_new_and_load_and_read_back. 17: antigravity_external_path_is_always_asked_outside_bypass. 19: manager::after_a_switch_.... 3, 9, 11, 20: through e2e outcomes only, no loop.

## Gaps

- AC 55 and the real-binary items (plan section 12) are manual. `antigravity_real_binary` stays ignored.
- AC 56 prose is read by a person.
- No single e2e runs all four CLIs through the queue: `antigravity_takes_its_turn_in_the_one_cli_queue` has claude, antigravity, codex; OpenCode's `fake_opencode` is private to `mod opencode_e2e`. The four-row rule is the manager property test.
- No lingering-Codex e2e. Codex's stopping flag is unit tested in `codex.rs` and the manager rule is unit tested.
- AC 57 e2e covers initialize, the version gate and before TurnStarted. `session/new`, `session/load`, `session/set_model` and `session/set_mode` share one stage wrapper (`open_session` inside `stage()`), checked by reading and by the unit test, not one e2e each.
- The S-4 log line, the daemon-log wording of the stall warning, and the debug log of bad lines are not asserted.
- The 10 minute defaults (permission, stall) and the 30 s stage default are covered only through `Timeouts::parse` and the shortened e2e values.
- `agy` honouring a session `cwd` (plan section 12, item 13) cannot be shown with a fake.
- A permission request that arrives while another is pending in the same session is not exercised.
- AC 50 scan skips `claude-mcp.json` (see the table of calls).
- macOS CI (`web / build` was still running at the time of the check) has not been read.
- `redact_bearer` masks a `Bearer` value only from 16 token characters, `ya29.` from 25 and `AIza` from 39 (commit a2070c5). The tests were lengthened to match. A short unknown bearer value in text is not masked by shape; known secrets (`GEMINI_API_KEY`, the zilong key) are masked by exact value in any length.
