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
