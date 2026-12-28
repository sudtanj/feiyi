# OpenCode provider: test-first tests

Written before the code, on a VM with no cargo. All of it has since landed; see Status at the end. The `.rs` files that remain here are not built. Files for modules that already have tests are fragments for the existing `mod tests`; the new modules (`http1`, `opencode_http`, `opencode_events`, `opencode`) are complete `mod tests` blocks and `config` is a new block at the end of `src/config.rs`.

Names marked ASSUMED in the files are signatures the plan leaves open: `spawn_with_retries`, `kill_group_with`, `prompt_body`, `sum_rss_mb`, the `State` field types, `opencode_env`'s argument type. Keep the behaviour, change the call.

E2E names are inside `mod opencode_e2e` (`opencode_e2e::opencode_...`), except `fake_opencode_server`, which must stay at the top level for the `--exact` filter the fake script uses.

## AC to test

| AC | Unit (file::test) | E2E (`tests/e2e.rs`) |
|---|---|---|
| 1 | providers_mod::only_known_providers_are_supported | opencode_is_listed_with_its_modes |
| 2 | providers_mod::opencode_modes_and_default | opencode_is_listed_with_its_modes |
| 3 | config::opencode_defaults | opencode_spawns_the_configured_binary |
| 4 | opencode::missing_binary_message_names_it, a_missing_binary_fails_the_turn_with_the_install_text | opencode_missing_binary_fails_the_turn_and_claude_still_works |
| 5 | config::opencode_defaults, the_readme_lists_the_five_variables_with_their_defaults | |
| 6, 12 | | opencode_turn_streams_text_reasoning_tools_and_usage |
| 7 | opencode_http::directories_reach_the_server_decoded_and_identical_in_query_and_header | opencode_two_projects_share_one_server_with_their_own_directories |
| 8, 9 | opencode::pick_port_fixed_free_and_busy | opencode_fixed_port_is_used, opencode_busy_fixed_port_fails_naming_it |
| 10 | opencode::port_in_use_signatures, port_race_stops_after_three_attempts | opencode_port_race_retries_then_gives_up, opencode_port_race_once_recovers |
| 11 | opencode::ready_line, ready_timeout, push_tail_clips_at_2_kib | opencode_exit_before_ready_reports_stderr_and_next_turn_restarts |
| 13 | | opencode_child_gets_agent_priority |
| 14 | opencode::should_reap_boundaries | opencode_idle_child_is_stopped_and_idle_zero_keeps_it |
| 15 | | opencode_takes_its_turn_in_the_one_cli_queue |
| 16 | manager::a_stopped_opencode_cli_wakes_the_queue_without_naming_an_agent | opencode_group_is_gone_before_the_next_cli_starts, opencode_slow_to_die_holds_claude_back, opencode_slow_to_die_holds_codex_back |
| 17 | manager::may_start_table | opencode_model_list_never_starts_the_server_while_another_cli_is_active, opencode_model_list_note_text_when_no_cache_and_not_active |
| 18 | | opencode_max_active_one_queues_the_second_turn |
| 19 | opencode_events::models_only_from_connected_or_api_sources, the_config_model_is_the_default_else_the_first | opencode_model_cache_survives_restart_and_corrupt_file_is_rebuilt |
| 20 | opencode_events::bad_cache_is_ignored | opencode_model_cache_survives_restart_and_corrupt_file_is_rebuilt |
| 21 | | opencode_no_provider_connected_fails_with_auth_login_text |
| 22 | manager::retryable_error_keeps_permanent_opencode_failures_out_of_the_retry_loop | opencode_unknown_or_slashless_model_fails_before_prompt_async |
| 23 | opencode_events::split_model_first_slash_only | opencode_model_with_a_slash_in_its_id_is_split_on_the_first_slash |
| 24 | opencode::prompt_body_fields, manager::opencode_modes_map_to_their_equivalents | opencode_modes_send_agent_and_bypass_allows_without_a_prompt |
| 25 | | opencode_new_agent_creates_a_session_in_its_directory |
| 26 | | opencode_resumes_a_stored_session_and_reports_a_missing_one |
| 27 | opencode::prompt_body_fields (omitted when empty) | opencode_sends_the_system_prompt_only_when_set |
| 28 | opencode_events::text_updates_emit_only_new_suffix, multibyte_text_is_cut_on_character_boundaries, rewritten_or_shorter_text_resets_without_panic_or_emission, any_partition_of_a_text_emits_the_final_text | opencode_turn_streams_text_reasoning_tools_and_usage |
| 29 | opencode_events::tool_parts_update_one_row, a_failed_tool_carries_its_message | opencode_turn_streams_text_reasoning_tools_and_usage, opencode_permission_deny_continues_and_tool_fails |
| 30 | opencode_events::busy_then_idle_once, idle_before_busy_is_ignored | opencode_turn_streams_text_reasoning_tools_and_usage |
| 31 | opencode_events::other_sessions_are_ignored | opencode_two_agents_streaming_at_once_do_not_mix |
| 32 | | opencode_stop_aborts_and_cancels |
| 33 | | opencode_stop_while_idle_is_a_no_op |
| 34 | opencode_events::session_error_fails_with_text_unchanged | opencode_session_error_fails_the_turn, opencode_prompt_http_error_fails_the_turn_with_the_body_text |
| 35 | | opencode_empty_turn_goes_through_the_retry_path |
| 36 | opencode_events::permission_asked_prompts_in_a_normal_mode, external_directory_and_doom_loop_are_rejected_in_bypass_and_asked_otherwise | opencode_permission_prompt_allow, opencode_external_directory_is_asked_outside_bypass, opencode_a_permission_reply_that_keeps_failing_fails_the_turn |
| 37 | | opencode_permission_deny_continues_and_tool_fails |
| 38 | | opencode_cancel_and_server_death_clear_pending_permission |
| 39 | opencode_events::step_finish_books_every_counter_and_adds_reasoning_to_output, apply_messages_skips_the_parts_of_earlier_turns, usage::opencode_step_books_what_opencode_reported_and_adds_up | opencode_turn_streams_text_reasoning_tools_and_usage |
| 40 | opencode_events::step_finish_dedupes_by_part_id, apply_messages_skips_the_parts_of_earlier_turns, booked_totals_equal_the_distinct_parts_in_any_order_with_repeats | opencode_turn_streams_text_reasoning_tools_and_usage |
| 41 | opencode_events::step_finish_missing_fields_count_as_zero | opencode_step_without_cost_shows_no_cost_reported |
| 42 | opencode_events::a_reported_zero_cost_is_not_unpriced, usage::opencode_step_never_replaces_a_reported_zero_with_a_list_price | opencode_turn_streams_text_reasoning_tools_and_usage |
| 43 | mcp::opencode_config_zilong_uses_a_file_reference, opencode_key_file_is_private_exact_rewritten_and_removed | opencode_config_carries_permissions_and_a_key_file_reference |
| 44 (dropped) | mcp::opencode_config_never_has_the_feiyi_server | opencode_config_carries_permissions_and_a_key_file_reference |
| 45 | mcp::opencode_config_without_mcp_has_permission_only | opencode_config_carries_permissions_and_a_key_file_reference |
| 46 | | opencode_never_writes_the_users_config_dir |
| 47 | mcp::opencode_env_allowlist, opencode::status_has_no_secret | opencode_child_has_only_allowlisted_variables_and_the_log_has_no_secret |
| 48 | config::the_readme_lists_the_five_variables_with_their_defaults (partial: review item) | |
| 49 | opencode::backoff_doubles_to_ten_seconds | opencode_stream_drop_reconnects_and_finishes_the_turn, opencode_fallback_event_path_when_global_is_404, opencode_dead_event_stream_fails_the_turn_and_stops_the_server, opencode_abort_that_never_ends_the_turn_is_ended_after_the_fallback, opencode_silent_turn_is_failed_by_the_stall_watchdog, opencode_cancel_during_the_cold_start_ends_the_turn_before_any_prompt |
| 50 | opencode_events::permission_rejects_what_the_guard_names_in_every_mode, a_symlink_to_the_auth_file_is_rejected, permission_verdicts, a_link_at_the_git_root_is_caught_from_a_subdirectory_chat, a_dangling_link_to_a_secret_is_not_a_new_file, hostile_permission_ids_get_no_step, bypass_answers_once_without_a_prompt; guard::blocks_the_opencode_auth_file_wherever_the_data_dir_is | opencode_bypass_rejects_external_directory_and_secret_reads, opencode_bypass_applies_only_to_the_live_bypass_turn, opencode_events_for_foreign_sessions_get_no_reply_and_no_usage |
| 51 | opencode::kill_group_* (three), stale_pid_files_only_match_opencode_serve | opencode_group_dies_on_{idle_reap,switch_to_claude,daemon_shutdown} (each plain and behind a launcher), opencode_stale_pid_file_is_swept_at_start (also a reused pid), opencode_key_file_goes_with_the_server_and_returns_with_the_next_one, opencode_server_that_ignores_the_password_is_not_used, opencode_output_over_64_kib_does_not_block_the_child, opencode_daemon_restart_resumes_by_session_id |
| 52 | opencode::redact_* (four), opencode_http::json_errors_carry_the_status_and_hide_secrets, client_errors_lose_bearer_values_the_password_and_the_extra_secret | opencode_child_has_only_allowlisted_variables_and_the_log_has_no_secret |
| 53 | opencode_http::valid_id_is_the_documented_regex, encode_segment_*, valid_cwd_*, percent_encode_* | opencode_hostile_ids_are_rejected_before_any_request, opencode_resume_with_a_different_session_directory_fails, opencode_directory_with_unicode_spaces_hash_and_ampersand_arrives_intact, opencode_directory_containing_a_percent_sequence_arrives_intact_or_is_refused |

Also: `http1::*` (hardening, push wrapper tests in `push.rs`), `opencode_http::sse_*` (every split point, CRLF, BOM, oversized event, never-ending line, huge chunk size), `switching_provider_to_opencode_maps_mode_and_drops_session`, `opencode_real_binary` (hand run, needs `OPENCODE_REAL_BIN` and `OPENCODE_REAL_MODEL`).

## Section 14 invariants as loops

1: `any_partition_of_a_text_emits_the_final_text`. 2: `booked_totals_equal_...`. 3: `percent_encode_round_trips_any_string`. 4: `sse_events_are_the_same_for_every_split_point`, `chunked_round_trip_for_any_split`. 5: `a_terminal_step_is_final`. 6: `other_sessions_are_ignored`. 7: `split_model_first_slash_only`. 9: `redact_holds_for_random_text_and_positions`. 10: `should_reap_boundaries`. 13: `valid_id_is_the_documented_regex` and the hostile e2e. 14: `permission_rejects_what_the_guard_names_in_every_mode`.

## Gaps

- Invariants 8, 11 (no `TurnCompleted` after `TurnFailed` is covered only by the Tracker's single terminal step), 12 (`CliStopped` once per generation) and 15 at adapter level need a `Manager` or a live `OpenCode`; only the e2e checks (`saw` file, group checks) reach them.
- The `CliStopped` wake versus the 2 s tick cannot be proven without a timing threshold; the e2e proves the order (the next CLI starts after the group is gone), not the speed.
- `Manager::shutdown` waiting on `is_stopping()` is checked end to end (`opencode_group_dies_on_daemon_shutdown`), not with an injected fake.
- AC 27's empty-prompt case is unit-only: the Token Saver prompts (always on, `src/token_saver/mod.rs:42`) keep `system` non-empty in the daemon.
- `opencode_slow_prompt_ack_is_not_sent_twice` takes about 40 s: the 30 s call timeout is fixed.
- An empty stored session id (AC 53) is not tested: whether the manager treats `""` as no session is unspecified.
- The pid file name and format are assumed (`home/opencode.pid`, `<pid> <start time>`); see `OPENCODE_PID_FILE` in `tests/e2e.rs`.
- Plan conflicts found: section 10 (AC 6) says the neutral cwd is `home/opencode-cwd`, D17 says `<runtime dir>/feiyi-opencode-<uid>` outside the state dir (the tests follow D17); the plan's `opencode_env` test says "first fourteen names" but lists fifteen (the tests allow fifteen).
- No real OpenCode ran: every shape in the fake is the plan's guess (plan section 12).

## Status

Every unit test file was pasted into its module and deleted from this directory. The e2e tests in `tests/e2e.rs` run in CI without the `test-first` marker; `fake_opencode_server` stays `#[ignore]` at the top level because it is the fake's binary, and `opencode_real_binary` stays ignored (it needs a real install).

Deviations from the pre-written tests:

- `opencode_model_cache_survives_restart_and_corrupt_file_is_rebuilt`: with a corrupt cache and OpenCode as the last-used CLI, listing starts the server and returns the rebuilt list, so the test expects 4 models instead of `[]`.
- `status_has_no_secret`: `debug_status` shows only the exit status in `lastExit`, not the output tail.
- `debug_status.version` is `null`: running `opencode --version` through the fake would add a spawn to the spawn counts the tests assert.
- The dead-stream limit and the abort fallback are shortened with `PASEO_OPENCODE_TEST_TIMEOUTS=<ms>`, which only the e2e tests set. The stall test uses the existing `PASEO_STALL_SECS=1` with `PASEO_RETRY_MAX=1`, because the watchdog is off at `PASEO_RETRY_MAX=0`.
- `opencode_port_race_retries_then_gives_up` runs with keep-warm off: with it on, the 2 s tick started a warm-up once the turn's start had failed, which added a second round of spawns.
- `opencode_group_is_gone_...` checks the leader pid only (the `saw` file); `opencode_slow_to_die_*` keeps the leader alive for 1 s after SIGTERM, so a Claude or Codex start that does not wait sees `opencode=alive`.

Tests added after the first QA pass, not in the table: `opencode_failed_abort_cancels_locally_and_next_turn_aborts_first`, `opencode_reply_falls_back_to_the_legacy_route_on_404`, `opencode_server_death_mid_turn_fails_the_turn_and_next_turn_restarts`, `opencode_provider_list_error_fails_the_turn_and_writes_no_cache`, `opencode_image_attachment_sends_text_and_a_note`, `opencode_stall_needs_a_running_turn_and_a_known_silence`, `basic_auth_uses_the_opencode_user`, `opencode_key_file_can_be_removed_and_removing_twice_is_fine`, `the_opencode_server_gets_proc_details`, `provider_entries_list_opencode_third`, `an_unrelated_opencode_file_in_a_project_is_fine`.
Known untested: `PASEO_OPENCODE_TEST_TIMEOUTS=0` falls back to the defaults (inline filter in `OpenCode::new`); AC 48 is only checked for the variable names, not the prose.
