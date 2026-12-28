// Goes into the existing `mod tests` of src/usage.rs (step 2 or 4). `use super::*;` and `fn ledger()` are already there.
// Uses `Sample::Step { model, counters }` from the OpenCode change. ASSUMED: Antigravity books Step samples with
// cost 0 and unpriced 0 (the plan says "cost 0", not that the "no cost reported" note applies).

    fn agy_step(model: &str, input: u64, cached: u64, output: u64) -> Sample {
        Sample::Step { model: model.into(), counters: Counters { input, cached, output, ..Default::default() } }
    }

    #[test]
    fn antigravity_books_tokens_at_cost_zero_under_its_own_provider() {
        let (mut l, dir) = ledger();
        let a = l.record("a", "antigravity", "flash", agy_step("flash", 1000, 200, 150));
        assert_eq!((a.tokens(), a.cost), (1350, 0.0));
        l.record("a", "antigravity", "flash", agy_step("flash", 500, 0, 50));
        assert_eq!(l.agent_total("a").unwrap().tokens(), 1900);
        assert_eq!(l.sum("antigravity", 1).tokens(), 1900);
        let cards = l.model_reports("antigravity", "Antigravity");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["id"], "antigravity:flash");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn antigravity_never_gets_a_list_price() {
        let (mut l, dir) = ledger();
        *PRICES.lock().unwrap() = Some(HashMap::from([("flash".to_string(), Price { input: 1.0, output: 1.0, cache_read: 1.0, cache_write: 1.0 })]));
        let booked = l.record("a", "antigravity", "flash", agy_step("flash", 1000, 0, 1000));
        assert_eq!((booked.tokens(), booked.cost), (2000, 0.0), "a subscription costs 0 here, whatever a model name matches in the price table");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn antigravity_leaves_other_providers_totals_alone() {
        let (mut l, dir) = ledger();
        l.record("a", "antigravity", "flash", agy_step("flash", 10, 0, 5));
        l.record("b", "opencode", "p/m", agy_step("p/m", 7, 0, 3));
        assert_eq!(l.sum("opencode", 1).tokens(), 10);
        assert_eq!(l.sum("antigravity", 1).tokens(), 15);
        let _ = std::fs::remove_dir_all(dir);
    }
