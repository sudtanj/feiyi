// Goes into src/providers/opencode_events.rs (new file, step 4). Signatures are the ones in plan section 3.2.
// Event shapes follow plan section 5 and are unverified against a real OpenCode (plan section 12, items 3 and 14).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Sample;
    use serde_json::{json, Value};

    const SID: &str = "ses_1";

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn ev(kind: &str, props: Value) -> Value {
        json!({ "type": kind, "properties": props })
    }
    fn busy(sid: &str) -> Value {
        ev("session.status", json!({ "sessionID": sid, "status": { "type": "busy" } }))
    }
    fn idle(sid: &str) -> Value {
        ev("session.idle", json!({ "sessionID": sid }))
    }
    fn role(sid: &str, mid: &str, role: &str) -> Value {
        ev("message.updated", json!({ "info": { "id": mid, "sessionID": sid, "role": role, "providerID": "prov", "modelID": "mod" } }))
    }
    fn part(sid: &str, mid: &str, pid: &str, kind: &str, extra: Value) -> Value {
        let mut p = json!({ "id": pid, "sessionID": sid, "messageID": mid, "type": kind });
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        ev("message.part.updated", json!({ "part": p }))
    }
    fn text(mid: &str, pid: &str, t: &str) -> Value {
        part(SID, mid, pid, "text", json!({ "text": t }))
    }
    fn delta(mid: &str, pid: &str, d: &str) -> Value {
        ev("message.part.delta", json!({ "sessionID": SID, "messageID": mid, "partID": pid, "field": "text", "delta": d }))
    }
    fn tool(call: &str, status: &str, output: Option<&str>, error: Option<&str>) -> Value {
        part(SID, "m1", &format!("prt_{call}"), "tool", json!({ "callID": call, "tool": "bash", "state": { "status": status, "input": { "command": "ls" }, "output": output, "error": error } }))
    }
    fn finish(pid: &str, tokens: Value, cost: Option<f64>) -> Value {
        let mut extra = json!({ "tokens": tokens });
        if let Some(c) = cost {
            extra["cost"] = json!(c);
        }
        part(SID, "m1", pid, "step-finish", extra)
    }
    fn asked(sid: &str, id: &str, permission: &str, patterns: &[&str], command: Option<&str>) -> Value {
        let metadata = command.map(|c| json!({ "command": c })).unwrap_or_else(|| json!({}));
        ev("permission.asked", json!({ "id": id, "sessionID": sid, "permission": permission, "patterns": patterns, "metadata": metadata }))
    }
    fn error(sid: &str, name: &str, data: Value) -> Value {
        ev("session.error", json!({ "sessionID": sid, "error": { "name": name, "data": data } }))
    }

    fn tracker() -> Tracker {
        Tracker::new(SID, 1_000, "prov/mod", false)
    }
    fn bypass_tracker() -> Tracker {
        Tracker::new(SID, 1_000, "prov/mod", true)
    }

    /// A tracker that already knows message `m1` is the assistant's, so its parts are not stashed.
    fn ready() -> Tracker {
        let mut t = tracker();
        t.apply(&role(SID, "m1", "assistant"));
        t
    }

    fn kind(s: &Step) -> &'static str {
        match s {
            Step::Busy => "busy",
            Step::Timeline(_) => "timeline",
            Step::Spend(_) => "spend",
            Step::Permission(_) => "permission",
            Step::Reply { .. } => "reply",
            Step::Idle => "idle",
            Step::Failed(_) => "failed",
            Step::Aborted => "aborted",
        }
    }
    fn kinds(steps: &[Step]) -> Vec<&'static str> {
        steps.iter().map(kind).collect()
    }
    fn texts(steps: &[Step], item_type: &str) -> Vec<String> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Timeline(v) if v["type"] == item_type => v["text"].as_str().map(String::from),
                _ => None,
            })
            .collect()
    }
    fn spend(steps: &[Step]) -> Vec<(String, crate::usage::Counters)> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Spend(Sample::Step { model, counters }) => Some((model.clone(), *counters)),
                _ => None,
            })
            .collect()
    }
    fn is_terminal(s: &Step) -> bool {
        matches!(s, Step::Idle | Step::Failed(_) | Step::Aborted)
    }

    // ---- text and reasoning (AC 28, invariant 1) ----

    #[test]
    fn text_updates_emit_only_new_suffix() {
        let mut t = ready();
        let mut got = Vec::new();
        for e in [text("m1", "p", "He"), text("m1", "p", "Hello"), delta("m1", "p", " wor"), text("m1", "p", "Hello wor"), text("m1", "p", "Hello wor")] {
            got.extend(texts(&t.apply(&e), "assistant_message"));
        }
        assert_eq!(got, ["He", "llo", " wor"]);
    }

    #[test]
    fn text_items_have_exactly_two_keys_so_the_manager_merges_them() {
        let steps = ready().apply(&text("m1", "p", "x"));
        let Step::Timeline(v) = &steps[0] else { panic!("{:?}", kinds(&steps)) };
        assert_eq!(v.as_object().unwrap().len(), 2, "{v}");
    }

    #[test]
    fn multibyte_text_is_cut_on_character_boundaries() {
        for (first, second, third) in [("\u{65e5}", "\u{65e5}\u{672c}", "\u{65e5}\u{672c}\u{8a9e}"), ("\u{1f600}", "\u{1f600}\u{1f600}", "\u{1f600}\u{1f600}!"), ("e", "e\u{301}", "e\u{301}x")] {
            let mut t = ready();
            let mut got = String::new();
            for e in [text("m1", "p", first), text("m1", "p", second), text("m1", "p", third)] {
                got += &texts(&t.apply(&e), "assistant_message").concat();
            }
            assert_eq!(got, third);
        }
        let mut t = ready();
        let mut got = String::new();
        for e in [delta("m1", "p", "\u{65e5}\u{672c}"), text("m1", "p", "\u{65e5}\u{672c}\u{8a9e}")] {
            got += &texts(&t.apply(&e), "assistant_message").concat();
        }
        assert_eq!(got, "\u{65e5}\u{672c}\u{8a9e}", "a delta moves the emitted length, the final update adds the rest");
    }

    #[test]
    fn rewritten_or_shorter_text_resets_without_panic_or_emission() {
        for (first, second) in [("\u{65e5}\u{672c}", "X\u{65e5}\u{672c}\u{8a9e}"), ("Hello", "Hell"), ("Hello", "Jello"), ("\u{65e5}\u{672c}\u{8a9e}", "\u{65e5}"), ("\u{1f600}x", "\u{1f601}x")] {
            let mut t = ready();
            t.apply(&text("m1", "p", first));
            assert!(texts(&t.apply(&text("m1", "p", second)), "assistant_message").is_empty(), "{first} -> {second}");
        }
        let mut t = ready();
        t.apply(&delta("m1", "p", "\u{e9}"));
        assert!(texts(&t.apply(&text("m1", "p", "\u{65e5}\u{672c}\u{8a9e}")), "assistant_message").is_empty(), "no common prefix with the delta text");
    }

    #[test]
    fn any_partition_of_a_text_emits_the_final_text() {
        let pool: Vec<char> = "ab Z\n\u{e9}\u{301}\u{65e5}\u{672c}\u{1f600}\u{202e}\u{5d0}".chars().collect();
        let mut seed = 99u64;
        for _ in 0..400 {
            let full: Vec<char> = (0..1 + xorshift(&mut seed) % 30).map(|_| pool[(xorshift(&mut seed) % pool.len() as u64) as usize]).collect();
            for field in ["assistant_message", "reasoning"] {
                let part_kind = if field == "reasoning" { "reasoning" } else { "text" };
                let mut t = ready();
                let mut got = String::new();
                let mut at = 0;
                while at < full.len() {
                    let next = (at + 1 + (xorshift(&mut seed) % 5) as usize).min(full.len());
                    let so_far: String = full[..next].iter().collect();
                    let piece: String = full[at..next].iter().collect();
                    let update = part(SID, "m1", "p", part_kind, json!({ "text": so_far }));
                    let event = if xorshift(&mut seed) % 2 == 0 || field == "reasoning" { update.clone() } else { delta("m1", "p", &piece) };
                    got += &texts(&t.apply(&event), field).concat();
                    if xorshift(&mut seed) % 3 == 0 {
                        got += &texts(&t.apply(&update), field).concat();
                    }
                    at = next;
                }
                let last: String = full.iter().collect();
                got += &texts(&t.apply(&part(SID, "m1", "p", part_kind, json!({ "text": last }))), field).concat();
                assert_eq!(got, full.iter().collect::<String>(), "{field}");
            }
        }
    }

    #[test]
    fn user_text_never_becomes_assistant_text() {
        let mut t = tracker();
        t.apply(&role(SID, "u1", "user"));
        assert!(t.apply(&text("u1", "pu", "the prompt")).is_empty());
        assert!(t.apply(&text("m9", "pu2", "before its role")).is_empty(), "stashed until the role is known");
        let flushed = texts(&t.apply(&role(SID, "m9", "assistant")), "assistant_message");
        assert_eq!(flushed, ["before its role"]);
        t.apply(&text("m8", "pu3", "stashed user text"));
        assert!(texts(&t.apply(&role(SID, "m8", "user")), "assistant_message").is_empty(), "dropped when the role is user");
    }

    #[test]
    fn synthetic_and_ignored_text_is_not_shown() {
        let mut t = ready();
        assert!(t.apply(&part(SID, "m1", "s", "text", json!({ "text": "x", "synthetic": true }))).is_empty());
        assert!(t.apply(&part(SID, "m1", "i", "text", json!({ "text": "x", "ignored": true }))).is_empty());
    }

    #[test]
    fn the_stash_is_bounded() {
        let mut t = tracker();
        for i in 0..100 {
            t.apply(&text(&format!("m{i}"), &format!("p{i}"), &format!("t{i}")));
        }
        let flushed = (0..100).filter(|i| !t.apply(&role(SID, &format!("m{i}"), "assistant")).is_empty()).count();
        assert_eq!(flushed, 64, "at most 64 messages are kept, the oldest dropped");
        let mut t = tracker();
        for p in 0..100 {
            t.apply(&text("m0", &format!("p{p}"), "x"));
        }
        assert!(t.apply(&role(SID, "m0", "assistant")).len() <= 32, "32 parts per message");
    }

    #[test]
    fn per_turn_maps_are_bounded_and_recent_entries_still_dedupe() {
        let mut t = ready();
        for i in 0..1000 {
            t.apply(&text("m1", &format!("p{i}"), "x"));
            t.apply(&tool(&format!("c{i}"), "completed", Some("o"), None));
            t.apply(&finish(&format!("s{i}"), json!({ "input": 1 }), Some(0.0)));
        }
        assert!(texts(&t.apply(&text("m1", "p999", "x")), "assistant_message").is_empty());
        assert!(spend(&t.apply(&finish("s999", json!({ "input": 1 }), Some(0.0)))).is_empty());
    }

    // ---- tools (AC 29) ----

    #[test]
    fn tool_parts_update_one_row() {
        let mut t = ready();
        let running = t.apply(&tool("call_1", "running", None, None));
        let done = t.apply(&tool("call_1", "completed", Some("file.txt"), None));
        let repeat = t.apply(&tool("call_1", "completed", Some("file.txt"), None));
        let item = |s: &[Step]| match &s[0] {
            Step::Timeline(v) => v.clone(),
            _ => panic!("{:?}", kinds(s)),
        };
        assert_eq!((item(&running)["callId"].as_str(), item(&running)["status"].as_str()), (Some("call_1"), Some("running")));
        assert_eq!((item(&done)["callId"].as_str(), item(&done)["status"].as_str()), (Some("call_1"), Some("completed")));
        assert_eq!(item(&done)["type"], "tool_call");
        assert!(repeat.is_empty(), "an unchanged status emits nothing");
        let pending = ready().apply(&tool("c2", "pending", None, None));
        assert_eq!(item(&pending)["status"], "running");
    }

    #[test]
    fn a_failed_tool_carries_its_message() {
        let steps = ready().apply(&tool("c", "error", None, Some("permission denied")));
        let Step::Timeline(v) = &steps[0] else { panic!() };
        assert_eq!((v["status"].as_str(), v["error"].as_str()), (Some("failed"), Some("permission denied")));
    }

    #[test]
    fn an_open_tool_is_closed_when_the_session_goes_idle() {
        let mut t = ready();
        t.apply(&busy(SID));
        t.apply(&tool("left_open", "running", None, None));
        let steps = t.apply(&idle(SID));
        assert_eq!(*kinds(&steps).last().unwrap(), "idle");
        assert!(steps.iter().any(|s| matches!(s, Step::Timeline(v) if v["callId"] == "left_open" && v["status"] != "running")), "{:?}", kinds(&steps));
        assert!(t.close_open_tools().is_empty(), "nothing left to close");
    }

    #[test]
    fn tool_detail_maps_names_and_clips_output() {
        for (name, want) in [("bash", "shell"), ("read", "read"), ("edit", "edit"), ("write", "write"), ("grep", "search"), ("glob", "search"), ("webfetch", "fetch"), ("task", "sub_agent"), ("mystery", "unknown")] {
            let detail = tool_detail(name, &json!({ "command": "ls", "filePath": "a.txt", "pattern": "x", "url": "https://e.x", "oldString": "a", "newString": "b", "content": "c" }), Some("out"));
            assert_eq!(detail["type"], want, "{name}: {detail}");
        }
        let big = "x".repeat(100_000);
        let detail = tool_detail("bash", &json!({ "command": "ls" }), Some(&big));
        assert_eq!(detail["output"].as_str().unwrap(), crate::providers::tools::clip(&big));
        let _ = tool_detail("bash", &Value::Null, None);
        let _ = tool_detail("edit", &json!("not an object"), Some(""));
    }

    // ---- lifecycle (AC 30, 34) ----

    #[test]
    fn busy_then_idle_once() {
        let mut t = tracker();
        assert_eq!(kinds(&t.apply(&busy(SID))), ["busy"]);
        assert!(t.busy_seen());
        assert!(t.apply(&busy(SID)).is_empty(), "a second busy adds nothing");
        assert_eq!(kinds(&t.apply(&idle(SID))), ["idle"]);
        assert!(t.apply(&idle(SID)).is_empty());
    }

    #[test]
    fn idle_before_busy_is_ignored() {
        let mut t = tracker();
        assert!(t.apply(&idle(SID)).is_empty(), "a late idle of the previous turn");
        assert!(!t.busy_seen());
        assert_eq!(kinds(&t.apply(&busy(SID))), ["busy"]);
    }

    #[test]
    fn status_idle_is_the_same_as_session_idle_and_assistant_activity_counts_as_busy() {
        let mut t = tracker();
        t.apply(&busy(SID));
        let steps = t.apply(&ev("session.status", json!({ "sessionID": SID, "status": { "type": "idle" } })));
        assert_eq!(kinds(&steps), ["idle"]);
        let mut t = ready();
        t.apply(&text("m1", "p", "hi"));
        assert_eq!(kinds(&t.apply(&idle(SID))), ["idle"], "activity without a busy event still ends the turn");
    }

    #[test]
    fn retry_status_is_a_warning_notification() {
        let mut t = tracker();
        t.apply(&busy(SID));
        let steps = t.apply(&ev("session.status", json!({ "sessionID": SID, "status": { "type": "retry", "message": "slow down", "attempt": 2 } })));
        assert_eq!(kinds(&steps), ["timeline"]);
        let Step::Timeline(v) = &steps[0] else { panic!() };
        assert!(v.to_string().contains("OpenCode is retrying: slow down") && v.to_string().contains("warning"), "{v}");
    }

    #[test]
    fn ignored_event_types_give_nothing() {
        let mut t = ready();
        for kind in ["server.heartbeat", "session.updated", "session.diff", "file.edited", "lsp.updated", "todo.updated", "message.part.removed", "permission.replied", "no.such.event"] {
            assert!(t.apply(&ev(kind, json!({ "sessionID": SID }))).is_empty(), "{kind}");
        }
        for k in ["step-start", "file", "snapshot", "patch", "agent", "compaction", "retry"] {
            assert!(t.apply(&part(SID, "m1", &format!("x{k}"), k, json!({}))).is_empty(), "{k}");
        }
    }

    #[test]
    fn session_error_fails_with_text_unchanged() {
        for (event, want) in [
            (error(SID, "ProviderError", json!({ "message": "rate limit exceeded: try later" })), "rate limit exceeded: try later"),
            (ev("session.error", json!({ "sessionID": SID, "error": { "name": "X", "message": "plain message" } })), "plain message"),
            (ev("session.error", json!({ "sessionID": SID, "error": { "name": "OnlyName" } })), "OnlyName"),
        ] {
            let mut t = tracker();
            t.apply(&busy(SID));
            match t.apply(&event).as_slice() {
                [Step::Failed(text)] => assert_eq!(text, want),
                other => panic!("{:?}", kinds(other)),
            }
        }
        let mut t = tracker();
        t.apply(&busy(SID));
        assert_eq!(kinds(&t.apply(&error(SID, "MessageAbortedError", json!({ "message": "aborted" })))), ["aborted"]);
        assert!(tracker().apply(&ev("session.error", json!({ "error": { "name": "NoSession" } }))).is_empty(), "no session id: ignored");
    }

    #[test]
    fn a_terminal_step_is_final() {
        let events = [busy(SID), text("m1", "p", "hi"), idle(SID), error(SID, "E", json!({ "message": "m" })), error(SID, "MessageAbortedError", json!({})), idle(SID), busy(SID)];
        let mut seed = 5u64;
        for _ in 0..500 {
            let mut t = ready();
            let mut ended = false;
            let mut terminals = 0;
            for _ in 0..8 {
                let steps = t.apply(&events[(xorshift(&mut seed) % events.len() as u64) as usize]);
                assert!(!(ended && !steps.is_empty()), "nothing follows a terminal step: {:?}", kinds(&steps));
                for s in &steps {
                    if is_terminal(s) {
                        terminals += 1;
                        ended = true;
                    }
                }
            }
            assert!(terminals <= 1);
        }
    }

    // ---- sessions (AC 31, invariant 6) ----

    #[test]
    fn other_sessions_are_ignored() {
        let mut t = ready();
        t.apply(&busy(SID));
        let foreign = [
            busy("ses_2"),
            idle("ses_2"),
            role("ses_2", "m1", "assistant"),
            part("ses_2", "m1", "p", "text", json!({ "text": "x" })),
            asked("ses_2", "per_1", "bash", &["ls"], Some("ls")),
            error("ses_2", "E", json!({ "message": "m" })),
            part("ses_2", "m1", "s", "step-finish", json!({ "tokens": { "input": 5 } })),
        ];
        let mut seed = 3u64;
        for _ in 0..200 {
            let e = &foreign[(xorshift(&mut seed) % foreign.len() as u64) as usize];
            assert!(t.apply(e).is_empty());
        }
        assert!(bypass_tracker().apply(&asked("ses_2", "per_1", "bash", &["ls"], Some("ls"))).is_empty(), "no reply for a foreign request even in bypass");
    }

    #[test]
    fn unwrap_event_returns_the_envelope_directory() {
        let plain = ev("session.idle", json!({}));
        let (event, dir) = unwrap_event(&plain);
        assert_eq!((event["type"].as_str(), dir), (Some("session.idle"), None));
        let wrapped = json!({ "directory": "/work/a", "payload": plain });
        let (event, dir) = unwrap_event(&wrapped);
        assert_eq!((event["type"].as_str(), dir), (Some("session.idle"), Some("/work/a")));
        assert_eq!(session_of(&ev("session.idle", json!({ "sessionID": "ses_9" }))), Some("ses_9"));
        assert_eq!(session_of(&role("ses_9", "m", "user")), Some("ses_9"));
        assert_eq!(session_of(&text("m", "p", "x")), Some(SID));
        assert_eq!(session_of(&ev("server.heartbeat", json!({}))), None);
        assert!(is_connected(&ev("server.connected", json!({}))) && !is_connected(&idle(SID)));
    }

    #[test]
    fn unknown_shapes_never_panic() {
        let values = [
            Value::Null,
            json!(1),
            json!("s"),
            json!([]),
            json!({}),
            json!({ "sessionID": 5 }),
            json!({ "part": "x" }),
            json!({ "part": { "type": 7 } }),
            json!({ "info": [] }),
            json!({ "sessionID": SID, "status": "busy" }),
            json!({ "sessionID": SID, "error": "text" }),
            json!({ "sessionID": SID, "part": { "type": "step-finish", "tokens": "many", "cost": "free" } }),
        ];
        let kinds_list = ["session.status", "session.idle", "session.error", "message.updated", "message.part.updated", "message.part.delta", "permission.asked", "server.connected"];
        for k in kinds_list {
            for v in &values {
                let mut t = tracker();
                let _ = t.apply(&json!({ "type": k, "properties": v }));
                let _ = t.apply(&json!({ "type": k }));
                let _ = t.apply(v);
                let _ = t.apply_messages(v);
            }
        }
    }

    // ---- reconcile after a stream gap ----

    #[test]
    fn apply_messages_fills_gaps_without_repeating() {
        let messages = |t: &str| {
            json!([
                { "info": { "id": "m1", "sessionID": SID, "role": "user" }, "parts": [{ "id": "u", "type": "text", "text": "prompt" }] },
                { "info": { "id": "m2", "sessionID": SID, "role": "assistant", "providerID": "prov", "modelID": "mod" },
                  "parts": [{ "id": "p", "sessionID": SID, "messageID": "m2", "type": "text", "text": t },
                            { "id": "s", "sessionID": SID, "messageID": "m2", "type": "step-finish", "tokens": { "input": 4, "output": 1 }, "cost": 0.5 }] }
            ])
        };
        let mut t = tracker();
        t.apply(&busy(SID));
        let first = t.apply_messages(&messages("Hello"));
        assert_eq!(texts(&first, "assistant_message"), ["Hello"]);
        assert_eq!(spend(&first).len(), 1);
        let again = t.apply_messages(&messages("Hello"));
        assert!(texts(&again, "assistant_message").is_empty() && spend(&again).is_empty(), "nothing repeats");
        assert_eq!(texts(&t.apply_messages(&messages("Hello!")), "assistant_message"), ["!"]);
        assert!(spend(&t.apply(&finish("s", json!({ "input": 4, "output": 1 }), Some(0.5)))).is_empty(), "the part id was already booked");
    }

    // ---- usage (AC 39-42, invariant 2) ----

    fn tokens(i: u64, o: u64, r: u64, cr: u64, cw: u64) -> Value {
        json!({ "input": i, "output": o, "reasoning": r, "cache": { "read": cr, "write": cw } })
    }

    #[test]
    fn step_finish_books_every_counter_and_adds_reasoning_to_output() {
        let mut t = ready();
        let got = spend(&t.apply(&finish("s1", tokens(100, 20, 5, 10, 3), Some(0.25))));
        let (model, c) = &got[0];
        assert_eq!(model, "prov/mod");
        assert_eq!((c.input, c.cached, c.cache_write, c.output), (100, 10, 3, 25));
        assert_eq!((c.cost, c.unpriced), (0.25, 0));
    }

    #[test]
    fn step_finish_dedupes_by_part_id() {
        let mut t = ready();
        assert_eq!(spend(&t.apply(&finish("s1", tokens(1, 1, 0, 0, 0), Some(1.0)))).len(), 1);
        assert!(spend(&t.apply(&finish("s1", tokens(1, 1, 0, 0, 0), Some(1.0)))).is_empty());
        assert_eq!(spend(&t.apply(&finish("s2", tokens(1, 1, 0, 0, 0), Some(1.0)))).len(), 1);
    }

    #[test]
    fn step_finish_missing_fields_count_as_zero() {
        let mut t = ready();
        let got = spend(&t.apply(&finish("s1", json!({ "input": 7 }), None)));
        let c = got[0].1;
        assert_eq!((c.input, c.cached, c.cache_write, c.output, c.cost), (7, 0, 0, 0, 0.0));
        assert_eq!(c.unpriced, c.tokens(), "no cost reported: the tokens are unpriced");
        for (i, odd) in [json!({}), Value::Null, json!({ "input": "many", "cache": "none" }), json!({ "input": -3, "output": 1.5 })].into_iter().enumerate() {
            let _ = t.apply(&part(SID, "m1", &format!("odd{i}"), "step-finish", json!({ "tokens": odd })));
        }
    }

    #[test]
    fn a_reported_zero_cost_is_not_unpriced() {
        let got = spend(&ready().apply(&finish("s1", tokens(5, 5, 0, 0, 0), Some(0.0))));
        assert_eq!((got[0].1.cost, got[0].1.unpriced), (0.0, 0));
    }

    #[test]
    fn step_model_falls_back_to_the_turn_model() {
        let mut t = Tracker::new(SID, 0, "fallback/model", false);
        let got = spend(&t.apply(&finish("s1", tokens(1, 1, 0, 0, 0), Some(0.0))));
        assert_eq!(got[0].0, "fallback/model");
    }

    #[test]
    fn booked_totals_equal_the_distinct_parts_in_any_order_with_repeats() {
        let mut seed = 21u64;
        for _ in 0..200 {
            let parts: Vec<(String, u64, u64, f64)> = (0..1 + xorshift(&mut seed) % 8).map(|i| (format!("s{i}"), xorshift(&mut seed) % 1000, xorshift(&mut seed) % 100, (xorshift(&mut seed) % 50) as f64 / 8.0)).collect();
            let mut sequence: Vec<usize> = (0..parts.len()).collect();
            sequence.extend((0..parts.len() * 2).map(|_| (xorshift(&mut seed) % parts.len() as u64) as usize));
            for i in (1..sequence.len()).rev() {
                sequence.swap(i, (xorshift(&mut seed) % (i as u64 + 1)) as usize);
            }
            let mut t = ready();
            let (mut tokens_sum, mut cost_sum) = (0u64, 0.0f64);
            for i in sequence {
                let (id, input, output, cost) = &parts[i];
                for (_, c) in spend(&t.apply(&finish(id, json!({ "input": input, "output": output }), Some(*cost)))) {
                    tokens_sum += c.tokens();
                    cost_sum += c.cost;
                }
            }
            let want_tokens: u64 = parts.iter().map(|p| p.1 + p.2).sum();
            let want_cost: f64 = parts.iter().map(|p| p.3).sum();
            assert_eq!(tokens_sum, want_tokens);
            assert!((cost_sum - want_cost).abs() < 1e-9, "{cost_sum} vs {want_cost}");
        }
    }

    // ---- permissions (AC 36, 50, invariants 14 and 15) ----

    #[test]
    fn permission_asked_prompts_in_a_normal_mode() {
        let mut t = tracker();
        t.apply(&busy(SID));
        let steps = t.apply(&asked(SID, "per_abc", "bash", &["echo hi"], Some("echo hi")));
        let [Step::Permission(ask)] = steps.as_slice() else { panic!("{:?}", kinds(&steps)) };
        assert_eq!(ask.request_id, "per_abc");
        let r = &ask.request;
        assert!(r["id"].as_str().unwrap().starts_with("perm-"), "{r}");
        assert_eq!((r["provider"].as_str(), r["name"].as_str(), r["kind"].as_str()), (Some("opencode"), Some("bash"), Some("tool")));
        assert_eq!(r["detail"]["type"], "shell");
        assert!(r["detail"]["command"].as_str().unwrap().contains("echo hi"));
        let other = tracker().apply(&asked(SID, "per_r", "read", &["src/**"], None));
        let [Step::Permission(ask)] = other.as_slice() else { panic!() };
        assert_eq!(ask.request["detail"]["type"], "plain_text");
    }

    #[test]
    fn bypass_answers_once_without_a_prompt() {
        let steps = bypass_tracker().apply(&asked(SID, "per_abc", "bash", &["echo hi"], Some("echo hi")));
        match steps.as_slice() {
            [Step::Reply { request_id, reply }] => assert_eq!((request_id.as_str(), *reply), ("per_abc", "once")),
            other => panic!("{:?}", kinds(other)),
        }
    }

    #[test]
    fn permission_rejects_what_the_guard_names_in_every_mode() {
        let cases: [(&str, &str, Option<&str>); 7] = [
            ("bash", "cat ~/.local/share/opencode/auth.json", Some("cat ~/.local/share/opencode/auth.json")),
            ("read", "/home/u/.local/share/opencode/auth.json", None),
            ("read", "/data/xdg/opencode/auth.json", None),
            ("bash", "echo $PASEO_PASSWORD", Some("echo $PASEO_PASSWORD")),
            ("bash", "printenv", Some("printenv")),
            ("read", "/home/u/.ssh/id_rsa", None),
            ("bash", "cat /proc/self/environ", Some("cat /proc/self/environ")),
        ];
        for bypass in [false, true] {
            for (permission, pattern, command) in cases {
                let mut t = Tracker::new(SID, 0, "p/m", bypass);
                t.apply(&busy(SID));
                match t.apply(&asked(SID, "per_x", permission, &[pattern], command)).as_slice() {
                    [Step::Reply { reply, .. }] => assert_eq!(*reply, "reject", "{pattern} bypass={bypass}"),
                    other => panic!("{pattern} bypass={bypass}: {:?}", kinds(other)),
                }
            }
            for permission in ["external_directory", "doom_loop"] {
                let steps = Tracker::new(SID, 0, "p/m", bypass).apply(&asked(SID, "per_x", permission, &["/etc/*"], None));
                assert!(matches!(steps.as_slice(), [Step::Reply { reply: "reject", .. }]), "{permission} bypass={bypass}");
            }
        }
    }

    #[test]
    fn permission_verdicts() {
        let state = "/home/u/.paseo-lite";
        let reject = |v: Verdict| matches!(v, Verdict::Reject(_));
        let p = |s: &str| vec![s.to_string()];
        assert!(matches!(permission_verdict("bash", &p("ls"), Some("ls"), false, state), Verdict::Ask));
        assert!(matches!(permission_verdict("bash", &p("ls"), Some("ls"), true, state), Verdict::Allow));
        assert!(matches!(permission_verdict("edit", &p("src/a.rs"), None, false, state), Verdict::Ask));
        assert!(reject(permission_verdict("external_directory", &p("/x"), None, true, state)));
        assert!(reject(permission_verdict("doom_loop", &[], None, false, state)));
        assert!(reject(permission_verdict("read", &p("/home/u/.paseo-lite/claude-mcp.json"), None, true, state)), "the state dir is secret");
        assert!(matches!(permission_verdict("read", &p("/home/u/.paseo-lite/roles/a.md"), None, true, state), Verdict::Allow), "roles stay readable");
        assert!(matches!(permission_verdict("read", &p("opencode.json"), None, true, state), Verdict::Allow), "a project opencode.json is not the auth file");
    }

    #[test]
    fn hostile_permission_ids_get_no_step() {
        let long = "a".repeat(65);
        for id in ["../x", "a/b", "a%2fb", "", "a b", long.as_str()] {
            for mut t in [tracker(), bypass_tracker()] {
                assert!(t.apply(&asked(SID, id, "bash", &["ls"], Some("ls"))).is_empty(), "{id:?}");
            }
        }
    }

    // ---- model list, cache, delivery ----

    #[test]
    fn split_model_first_slash_only() {
        assert_eq!(split_model("openrouter/anthropic/claude-x").unwrap(), ("openrouter".into(), "anthropic/claude-x".into()));
        assert_eq!(split_model("a/b").unwrap(), ("a".into(), "b".into()));
        for bad in ["", "noslash", "/model", "provider/"] {
            assert!(split_model(bad).is_err(), "{bad:?}");
        }
        let mut seed = 13u64;
        let pool: Vec<char> = "abc-_.:\u{e9}\u{65e5}\u{1f600} ".chars().collect();
        for _ in 0..500 {
            let mut make = |min: u64| -> String { (0..min + xorshift(&mut seed) % 6).map(|_| pool[(xorshift(&mut seed) % pool.len() as u64) as usize]).collect() };
            let (p, m) = (make(1), format!("{}/{}", make(1), make(0)));
            assert_eq!(split_model(&format!("{p}/{m}")).unwrap(), (p, m));
        }
    }

    // Fixture shapes are unverified: `models` as an object keyed by id and as an array.
    fn catalog() -> Value {
        json!({
            "all": [
                { "id": "anthropic", "name": "Anthropic", "source": "env", "models": { "claude-x": { "id": "claude-x", "name": "Claude X" }, "claude-a": { "id": "claude-a", "name": "Claude A" } } },
                { "id": "openrouter", "name": "OpenRouter", "source": "env", "models": [{ "id": "anthropic/claude-x", "name": "Claude X via OR" }] },
                { "id": "hosted", "name": "Hosted", "source": "api", "models": { "m": { "id": "m", "name": "M" } } },
                { "id": "idle", "name": "Idle", "source": "env", "models": { "z": { "id": "z", "name": "Z" } } }
            ],
            "connected": ["anthropic", "openrouter"]
        })
    }

    #[test]
    fn models_only_from_connected_or_api_sources() {
        let list = build_models(&catalog(), &json!({}));
        let all = list.as_array().unwrap();
        let ids: Vec<&str> = all.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 4, "{ids:?}");
        for want in ["anthropic/claude-x", "anthropic/claude-a", "openrouter/anthropic/claude-x", "hosted/m"] {
            assert!(ids.contains(&want), "{want} in {ids:?}");
        }
        assert!(!ids.contains(&"idle/z"));
        assert_eq!(all[0]["provider"], "opencode");
        let labels: Vec<&str> = all.iter().map(|m| m["label"].as_str().unwrap()).collect();
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        assert_eq!(labels, sorted, "sorted by label");
        let claude = all.iter().find(|m| m["id"] == "anthropic/claude-a").unwrap();
        assert_eq!(claude["label"], "Anthropic / Claude A");
        assert_eq!(all.iter().filter(|m| m["isDefault"] == true).count(), 1);
        assert!(all.iter().all(|m| m.get("thinkingOptions").is_none()));
    }

    #[test]
    fn the_config_model_is_the_default_else_the_first() {
        let list = build_models(&catalog(), &json!({ "model": "openrouter/anthropic/claude-x" }));
        let default = list.as_array().unwrap().iter().find(|m| m["isDefault"] == true).unwrap();
        assert_eq!(default["id"], "openrouter/anthropic/claude-x");
        let list = build_models(&catalog(), &json!({ "model": "gone/model" }));
        assert_eq!(list.as_array().unwrap().iter().filter(|m| m["isDefault"] == true).count(), 1);
        assert_eq!(list[0]["isDefault"], true, "the first when the config model is not listed");
    }

    #[test]
    fn empty_or_odd_catalogs_give_an_empty_list() {
        for v in [json!({}), Value::Null, json!({ "all": [], "connected": [] }), json!({ "all": "x" }), json!({ "all": [{ "id": "p" }], "connected": ["p"] }), json!([])] {
            assert_eq!(build_models(&v, &Value::Null), json!([]), "{v}");
        }
    }

    #[test]
    fn bad_cache_is_ignored() {
        let good = json!([{ "provider": "opencode", "id": "p/m", "label": "P / M", "description": "P", "isDefault": true }]);
        assert_eq!(parse_cache(good.to_string().as_bytes()).unwrap(), good);
        for bad in [&b""[..], b"{not json", b"[{\"id\":", b"{}", b"\"x\"", b"[1,2]", b"[{\"label\":\"no id\"}]", b"\x00\x01\x02", b"null"] {
            assert!(parse_cache(bad).is_none(), "{}", String::from_utf8_lossy(bad).escape_debug());
        }
    }

    #[test]
    fn delivered_checks_text_and_time() {
        let user = |text: &str, created: u64| json!({ "info": { "role": "user", "time": { "created": created } }, "parts": [{ "type": "text", "text": text }] });
        let messages = json!([user("older", 100), user("the prompt", 10_500)]);
        assert!(delivered(&messages, "the prompt", 10_000));
        assert!(!delivered(&messages, "never sent", 10_000));
        assert!(!delivered(&json!([user("the prompt", 100)]), "the prompt", 10_000), "same text from an earlier turn");
        assert!(!delivered(&json!({}), "x", 0) && !delivered(&Value::Null, "x", 0) && !delivered(&json!([]), "x", 0));
        assert!(!delivered(&json!([{ "info": { "role": "assistant", "time": { "created": 10_500 } }, "parts": [{ "type": "text", "text": "the prompt" }] }]), "the prompt", 10_000), "assistant text is not delivery");
    }
}
