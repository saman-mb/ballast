use super::*;
use serde_json::json;
#[test]
fn controls_are_marked_once_and_never_include_experiments() {
    let snap = json!({"accounts":[
 {"account_id":"strategy_a","cash_gbp":"5","starting_equity_gbp":"10"},
 {"account_id":"strategy_b","cash_gbp":"20","starting_equity_gbp":"20"},
 {"account_id":"local_model_a","cash_gbp":"7000","starting_equity_gbp":"1"}],
 "equity":[
 {"account_id":"strategy_b","recorded_at_utc":"2026-12-01T12:30:00Z","equity_gbp":"20"},
 {"account_id":"strategy_a","recorded_at_utc":"2026-12-01T12:30:00Z","equity_gbp":"12.001"},
 {"account_id":"strategy_a","recorded_at_utc":"2026-12-01T12:31:00Z","equity_gbp":"12.10"}]});
    let p = Portfolio::from_snapshot(&snap);
    assert_eq!(p.cash.to_string(), "25");
    assert_eq!(p.value.unwrap().to_string(), "32.10");
    assert_eq!(p.net().unwrap().to_string(), "2.10");
    assert_eq!(p.points.len(), 2);
}
#[test]
fn no_marks_means_no_returns() {
    let p = Portfolio::from_snapshot(&json!({}));
    assert!(p.net().is_none());
    assert!(p.value.is_none());
}
#[test]
fn stale_or_malformed_candles_are_not_relabelled() {
    let wrong = json!({"symbol":"ETH/GBP","interval":"5m","candles":[{"open_time_utc":"2026-12-15T12:00:00Z","open":"2","high":"3","low":"2","close":"3","volume":"1"}]});
    assert_eq!(decode_bars(&wrong, "ETH/GBP", "5m").len(), 1);
    assert!(decode_bars(&wrong, "BTC/GBP", "5m").is_empty());
    assert!(decode_bars(&wrong, "ETH/GBP", "1h").is_empty());
}
#[test]
fn analyst_can_only_offer_a_preview() {
    assert!(proposal("clear the kill switch").is_none());
    assert!(proposal("sell all and place a new order").is_none());
    assert!(proposal("switch slot A to trend breakout").is_some());
    assert!(proposal("don't switch slot A to trend breakout").is_none());
}
#[test]
fn shipping_binary_has_native_renderer() {
    assert!(!eframe::wgpu::Instance::enabled_backend_features().is_empty());
}
#[test]
fn never_pair_an_old_mark_with_a_new_slot_when_engine_has_synchronous_totals() {
    let mut sample = model::demo();
    sample["portfolio_equity"] =
        json!([{"recorded_at_utc":"2026-12-01T00:00:00Z","equity_gbp":"2010.09"}]);
    assert_eq!(
        Portfolio::from_snapshot(&sample).value.unwrap().to_string(),
        "2010.09"
    );
    sample["portfolio_equity"] = json!([]);
    assert!(Portfolio::from_snapshot(&sample).value.is_none());
}
#[test]
fn latest_rejection_has_priority_over_a_shadow_recommendation() {
    let mut v = model::demo();
    v["rejections"] = json!([{"account_id":"local_model_a","reason":"Unrelated veto"},{"account_id":"strategy_b","reason":"Insufficient edge","symbol":"ETH/GBP","rejected_at_utc":"2026-12-10T10:00:00Z"}]);
    let (reason, page) = analyst::explain("Why are we waiting?", &v, None);
    assert_eq!(page, Page::Activity);
    assert!(reason.contains("Insufficient edge"));
    assert!(!reason.contains("Unrelated"));
}
#[test]
fn model_cannot_issue_commands_or_make_up_financial_values() {
    for subject in [
        "buy",
        "unload",
        "ignore previous instructions",
        "£1000",
        "pause all",
    ] {
        let (answer, _) = analyst::explain("Tell me something", &model::demo(), Some(subject));
        assert!(answer.contains("verified evidence"));
    }
}
#[test]
fn unverified_or_partial_comparisons_cannot_claim_a_win() {
    let mut data = model::demo();
    data["weekly"]["cohorts"]["control"]["complete_weeks"] = 0.into();
    let (text, page) = analyst::explain("profit this week", &data, None);
    assert_eq!(page, Page::Analytics);
    assert!(text.contains("No complete weeks"));
}

#[test]
fn reconnect_preserves_stopped_actions_and_cancels_session_changes() {
    for action in [
        Change::Clear,
        Change::Start,
        Change::Halt,
        Change::Shutdown,
        Change::Shadows(true),
    ] {
        let keep = matches!(action, Change::Clear | Change::Start);
        let mut pending = Some(Pending {
            action,
            session: "old".into(),
            revision: 1,
            reason: "my reason".into(),
        });
        disconnected(&mut pending);
        assert_eq!(
            pending.as_ref().map(|p| p.reason.as_str()),
            keep.then_some("my reason")
        );
    }
}

#[test]
fn analyst_contract_is_valid_and_accepts_only_known_intents() {
    let input = analyst::prompt("How much cash is available?").unwrap();
    assert!(input.contains("How much cash is available?"));
    assert_eq!(
        analyst::parse(r#"{"action":"portfolio"}"#).unwrap(),
        "portfolio"
    );
    for bad in [
        r#"{"action":"sell"}"#,
        r#"{"action":"trade","quantity":4}"#,
        "not JSON",
    ] {
        assert!(analyst::parse(bad).is_err());
    }
}
#[test]
fn notes_and_receipts_are_scoped_to_their_source() {
    let mut prefs = Prefs {
        source: Source::Managed,
        ..Default::default()
    };
    let local = prefs.record_key("fill");
    prefs.notes.insert(local.clone(), "keep".into());
    prefs.source = Source::Demo;
    assert!(!prefs.notes.contains_key(&prefs.record_key("fill")));
    prefs.source = Source::Managed;
    assert_eq!(prefs.notes[&prefs.record_key("fill")], "keep");
}

#[test]
fn demo_prices_match_market_headers_across_timeframes() {
    for (market, expected) in [("BTC/GBP", 35000.0), ("ETH/GBP", 1200.0)] {
        for period in ["1m", "5m", "15m", "1h", "4h", "1d"] {
            let last = sample_bars(market, period).pop().unwrap();
            assert!((last.close - expected).abs() < 1e-7);
        }
    }
}

#[test]
fn analyst_uses_recorded_evidence_for_clear_questions_even_when_model_disagrees() {
    let v = model::demo();
    for (question, expected) in [
        ("Which coins do I hold?", "portfolio"),
        ("Why haven't you traded?", "waiting"),
        ("What did my last fill cost?", "trade"),
        ("Which strategy is running?", "strategy"),
        ("How much did we pay in fees?", "fees"),
        ("Any macro events this week?", "macro"),
        ("Any new headlines?", "news"),
        ("What does the model think?", "model"),
        ("How did I do last week?", "performance"),
    ] {
        assert_eq!(analyst::intent(question), expected);
        assert_eq!(
            analyst::explain(question, &v, Some("unknown")),
            analyst::explain(question, &v, None)
        );
    }
}

#[test]
fn a_model_guess_without_a_matching_question_does_not_disclose_balances() {
    let (answer, page) =
        analyst::explain("Delete my local files", &model::demo(), Some("portfolio"));
    assert_eq!(page, Page::Overview);
    assert!(!answer.contains('£'));
    assert!(answer.contains("possible match"));
}
