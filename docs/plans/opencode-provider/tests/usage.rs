// Goes into the existing `mod tests` of src/usage.rs (step 4). `use super::*;` and `fn ledger()` are already there.
// Every existing `Counters { .. }` literal in the file also needs `unpriced` (or `..Default::default()`).

    fn step(model: &str, input: u64, output: u64, cost: f64, unpriced: u64) -> Sample {
        Sample::Step { model: model.into(), counters: Counters { input, output, cost, unpriced, ..Default::default() } }
    }

    #[test]
    fn counters_without_unpriced_still_load_and_since_resets_it() {
        let old: Counters = serde_json::from_str(r#"{"input":5,"cached":1,"cacheWrite":0,"output":2,"cost":0.5}"#).unwrap();
        assert_eq!((old.input, old.unpriced), (5, 0));
        let newer = Counters { input: 10, unpriced: 7, ..Default::default() };
        let prev = Counters { input: 4, unpriced: 3, ..Default::default() };
        assert_eq!(newer.since(&prev).unwrap().unpriced, 0, "Claude and Codex deltas never carry unpriced");
        let mut sum = Counters { unpriced: 5, ..Default::default() };
        sum.add(&Counters { unpriced: 7, ..Default::default() });
        assert_eq!(sum.unpriced, 12);
    }

    #[test]
    fn opencode_step_books_what_opencode_reported_and_adds_up() {
        let (mut l, dir) = ledger();
        let a = l.record("a", "opencode", "p/m", step("p/m", 100, 25, 0.25, 0));
        assert_eq!((a.tokens(), a.cost), (125, 0.25));
        l.record("a", "opencode", "p/m", step("p/m", 50, 10, 0.125, 0));
        let total = l.agent_total("a").unwrap();
        assert_eq!((total.tokens(), total.cost), (185, 0.375));
        assert_eq!(l.sum("opencode", 1).tokens(), 185);
        let cards = l.model_reports("opencode", "OpenCode");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["id"], "opencode:p/m");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opencode_step_never_replaces_a_reported_zero_with_a_list_price() {
        let (mut l, dir) = ledger();
        *PRICES.lock().unwrap() = Some(HashMap::from([("free/local-model".to_string(), Price { input: 1.0, output: 1.0, cache_read: 1.0, cache_write: 1.0 })]));
        let booked = l.record("a", "opencode", "free/local-model", step("free/local-model", 1000, 1000, 0.0, 0));
        assert_eq!((booked.tokens(), booked.cost), (2000, 0.0), "free models stay free");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opencode_step_leaves_the_claude_cursor_alone() {
        let (mut l, dir) = ledger();
        assert_eq!(l.record("a", "claude", "", claude("s1", 100, 10, 0.5)).tokens(), 110);
        l.record("a", "opencode", "p/m", step("p/m", 40, 2, 0.1, 0));
        let d = l.record("a", "claude", "", claude("s1", 150, 30, 0.75));
        assert_eq!((d.input, d.output), (50, 20), "the delta is against the first Claude sample, not the Step");
        assert_eq!(l.agent_total("a").unwrap().tokens(), 110 + 42 + 70);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opencode_no_cost_reported_card() {
        let (mut l, dir) = ledger();
        l.record("a", "opencode", "free/model", step("free/model", 10, 5, 0.0, 15));
        l.record("a", "opencode", "paid/model", step("paid/model", 10, 5, 0.5, 0));
        l.record("a", "opencode", "zero/model", step("zero/model", 10, 5, 0.0, 0));
        l.record("a", "opencode", "mixed/model", step("mixed/model", 10, 5, 0.5, 0));
        l.record("a", "opencode", "mixed/model", step("mixed/model", 10, 5, 0.0, 15));
        let cards = l.model_reports("opencode", "OpenCode");
        let text = |id: &str| cards.iter().find(|c| c["id"] == id).unwrap_or_else(|| panic!("no card {id}"))["report"]["details"].to_string();
        assert!(text("opencode:free/model").contains("no cost reported"), "unpriced tokens and no cost");
        assert!(!text("opencode:paid/model").contains("no cost reported"));
        assert!(!text("opencode:zero/model").contains("no cost reported"), "a reported 0 is a cost");
        assert!(!text("opencode:mixed/model").contains("no cost reported"), "some cost was reported");
        let balances = cards.iter().find(|c| c["id"] == "opencode:free/model").unwrap()["report"]["balances"].to_string();
        assert!(balances.contains("tokens-all"), "the numeric balances stay");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opencode_step_sums_for_any_order_of_samples() {
        let (mut l, dir) = ledger();
        let mut seed = 123u64;
        let mut want = 0u64;
        for _ in 0..200 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let (input, output) = (seed % 1000, (seed >> 20) % 100);
            want += input + output;
            l.record("a", "opencode", "p/m", step("p/m", input, output, 0.0, input + output));
        }
        assert_eq!(l.agent_total("a").unwrap().tokens(), want);
        assert_eq!(l.agent_total("a").unwrap().unpriced, want);
        let _ = std::fs::remove_dir_all(dir);
    }
