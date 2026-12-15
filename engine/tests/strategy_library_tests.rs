#![forbid(unsafe_code)]

use ballast_engine::domain::{CandleInterval, Symbol};
use ballast_engine::observability::TelemetrySnapshot;
use ballast_engine::regime::Regime;
use ballast_engine::runtime::{cli_set_strategy, run_daemon_until_shutdown, DaemonConfig};
use ballast_engine::strategy::ema_momentum::EmaMomentumStrategy;
use ballast_engine::strategy::library::{normalize_strategy_id, strategy_catalog, PausedStrategy};
use ballast_engine::strategy::volatility_squeeze::VolatilitySqueezeStrategy;
use ballast_engine::strategy::{ClosedCandle, IntentKind, Strategy};
use ballast_engine::PaperLedger;
use chrono::{TimeZone, Utc};
use futures_util::StreamExt;
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_tungstenite::accept_async;

fn make_candle(
    symbol: &str,
    interval: CandleInterval,
    idx: i64,
    open: Decimal,
    high: Decimal,
    low: Decimal,
    close: Decimal,
) -> ClosedCandle {
    let open_time =
        Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap() + chrono::Duration::minutes(idx * 5);
    ClosedCandle {
        symbol: Symbol::parse(symbol).unwrap(),
        interval,
        open_time,
        close_time: open_time + chrono::Duration::minutes(5),
        open,
        high,
        low,
        close,
        volume: Decimal::new(10, 0),
    }
}

#[test]
fn ema_momentum_enters_on_bullish_cross_in_trend_and_exits_on_hard_stop() {
    let mut strat = EmaMomentumStrategy::default();
    let eq = Decimal::new(1000, 0);
    let sym = Symbol::parse("BTC/GBP").unwrap();

    // Downtrend / flat then gentle rise to put fast EMA <= slow EMA, then cross above.
    for i in 0..24 {
        let px = Decimal::new(1000 - (i % 4), 0);
        let c = make_candle(
            "BTC/GBP",
            CandleInterval::M5,
            i,
            px,
            px + Decimal::ONE,
            px - Decimal::ONE,
            px,
        );
        assert!(strat
            .on_closed_candle(&c, Regime::Range, Decimal::ZERO, eq)
            .is_none());
    }

    // Push slightly down then up in Trend so EMA(9) crosses above EMA(21) with RSI in [50, 70].
    let mut got_entry = None;
    for step in 0..8 {
        let px = Decimal::new(1001 + step * 3, 0);
        let c = make_candle(
            "BTC/GBP",
            CandleInterval::M5,
            24 + step,
            px - Decimal::ONE,
            px + Decimal::TWO,
            px - Decimal::TWO,
            px,
        );
        if let Some(intent) = strat.on_closed_candle(&c, Regime::Trend, Decimal::ZERO, eq) {
            got_entry = Some(intent);
            break;
        }
    }
    let entry = got_entry.expect("expected EMA momentum entry on bullish cross");
    assert_eq!(entry.kind, IntentKind::EnterLong);
    let entry_px = entry.limit_price.unwrap();
    strat.on_fill(
        &sym,
        ballast_engine::signal::Side::Buy,
        entry_px,
        entry.quantity,
    );

    // Intra-bar 2% hard stop triggers ExitLong on tick.
    let stop_px = entry_px * Decimal::new(97, 2);
    let exit = strat
        .on_tick(&sym, stop_px, entry.quantity, Utc::now())
        .expect("expected 2% hard stop exit");
    assert_eq!(exit.kind, IntentKind::ExitLong);
}

#[test]
fn ema_momentum_warmup_emits_no_intents() {
    let mut strat = EmaMomentumStrategy::default();
    for i in 0..30 {
        let px = Decimal::new(1000 + i * 2, 0);
        let c = make_candle(
            "BTC/GBP",
            CandleInterval::M5,
            i,
            px,
            px + Decimal::ONE,
            px - Decimal::ONE,
            px,
        );
        strat.warmup_candle(&c);
    }
    assert!(strat.symbol_states().is_empty());
}

#[test]
fn volatility_squeeze_enters_after_tight_compression_and_breakout() {
    let mut strat = VolatilitySqueezeStrategy::default();
    let eq = Decimal::new(1000, 0);
    let sym = Symbol::parse("ETH/GBP").unwrap();

    // Tight flat compression (bandwidth ~ 0% <= 1.2%).
    for i in 0..22 {
        let px = Decimal::new(2000, 0) + Decimal::from(i % 2);
        let c = make_candle(
            "ETH/GBP",
            CandleInterval::M5,
            i,
            px,
            px + Decimal::ONE,
            px - Decimal::ONE,
            px,
        );
        assert!(strat
            .on_closed_candle(&c, Regime::Range, Decimal::ZERO, eq)
            .is_none());
    }

    // Breakout bar cleanly above upper Bollinger Band with strong RSI.
    let breakout = make_candle(
        "ETH/GBP",
        CandleInterval::M5,
        22,
        Decimal::new(2001, 0),
        Decimal::new(2030, 0),
        Decimal::new(2000, 0),
        Decimal::new(2028, 0),
    );
    let intent = strat
        .on_closed_candle(&breakout, Regime::Range, Decimal::ZERO, eq)
        .expect("expected volatility squeeze breakout entry");
    assert_eq!(intent.kind, IntentKind::EnterLong);

    // Warmup never creates pending state.
    let mut warm_strat = VolatilitySqueezeStrategy::default();
    warm_strat.warmup_candle(&breakout);
    assert!(warm_strat.symbol_states().is_empty());

    // Fill & 2.5% hard stop tick exit.
    strat.on_fill(
        &sym,
        ballast_engine::signal::Side::Buy,
        Decimal::new(2028, 0),
        intent.quantity,
    );
    let exit = strat
        .on_tick(&sym, Decimal::new(1970, 0), intent.quantity, Utc::now())
        .expect("expected 2.5% hard stop exit");
    assert_eq!(exit.kind, IntentKind::ExitLong);
}

#[test]
fn paused_strategy_never_enters_and_protects_inherited_position() {
    let mut strat = PausedStrategy::new();
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let c = make_candle(
        "BTC/GBP",
        CandleInterval::M5,
        0,
        Decimal::new(60000, 0),
        Decimal::new(60100, 0),
        Decimal::new(59900, 0),
        Decimal::new(60050, 0),
    );
    assert!(strat
        .on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
        .is_none());

    // Simulate inherited position from a previous strategy.
    strat.rehydrate_symbol_states(vec![(
        sym.clone(),
        ballast_engine::strategy::SymbolTradeState {
            entry_price: Some(Decimal::new(60000, 0)),
            peak_since_entry: Some(Decimal::new(60000, 0)),
            pending_entry: false,
            pending_exit: false,
            bars_held: 2,
        },
    )]);
    let exit = strat
        .on_tick(&sym, Decimal::new(58000, 0), Decimal::new(1, 2), Utc::now())
        .expect("paused strategy must keep 3% protective hard stop");
    assert_eq!(exit.kind, IntentKind::ExitLong);
}

#[test]
fn strategy_catalog_and_cli_set_strategy_validate_and_persist() {
    let catalog = strategy_catalog();
    assert_eq!(catalog.len(), 5);
    for spec in &catalog {
        assert!(
            !spec.how_it_works.is_empty(),
            "empty how_it_works on {}",
            spec.id
        );
        assert!(
            !spec.entry_rules.is_empty(),
            "empty entry_rules on {}",
            spec.id
        );
        assert!(
            !spec.exit_rules.is_empty(),
            "empty exit_rules on {}",
            spec.id
        );
    }
    assert_eq!(normalize_strategy_id("strategy_a"), Some("trend_breakout"));
    assert_eq!(
        normalize_strategy_id("strategy_b_range_mean_reversion"),
        Some("range_mean_reversion")
    );
    assert_eq!(normalize_strategy_id("off"), Some("paused"));
    assert_eq!(normalize_strategy_id("nonexistent"), None);

    let dir = tempdir().unwrap();
    let db = dir.path().join("strat.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    ledger
        .ensure_account("strategy_a_shadow", Decimal::new(1000, 0))
        .unwrap();
    drop(ledger);

    let msg = cli_set_strategy(&db, "strategy_a", "ema_momentum").unwrap();
    assert!(msg.contains("EMA Momentum"), "{msg}");

    let ledger = PaperLedger::open_read_only(&db).unwrap();
    let map = ledger.load_account_strategies().unwrap();
    assert_eq!(
        map.get("strategy_a").map(String::as_str),
        Some("ema_momentum")
    );
    assert_eq!(
        map.get("strategy_a_shadow").map(String::as_str),
        Some("ema_momentum")
    );

    assert!(cli_set_strategy(&db, "strategy_c", "ema_momentum").is_err());
    assert!(cli_set_strategy(&db, "strategy_a", "does_not_exist").is_err());
}

#[tokio::test]
async fn live_daemon_hot_swaps_strategy_on_cli_set_strategy() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("hotswap.sqlite");

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });

    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let health_addr = probe.local_addr().unwrap();
    drop(probe);

    let (tx, rx) = watch::channel(false);
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        health_bind: health_addr,
        ..DaemonConfig::default()
    };

    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });

    // Wait for /telemetry to come up.
    let mut initial = None;
    for _ in 0..30 {
        if let Ok(t) = fetch_telemetry(health_addr).await {
            initial = Some(t);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let initial = initial.expect("telemetry endpoint did not start");
    assert_eq!(initial.strategy_library.len(), 5);
    assert!(initial
        .active_strategies
        .iter()
        .any(|s| s.account_id == "strategy_b" && s.strategy_id == "range_mean_reversion"));

    // Hot-swap strategy_b -> ema_momentum via the operator CLI function.
    cli_set_strategy(&db, "strategy_b", "ema_momentum").unwrap();

    let mut swapped = false;
    for _ in 0..30 {
        if let Ok(t) = fetch_telemetry(health_addr).await {
            if t.active_strategies
                .iter()
                .any(|s| s.account_id == "strategy_b" && s.strategy_id == "ema_momentum")
            {
                swapped = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        swapped,
        "daemon did not hot-swap strategy_b to ema_momentum"
    );

    let _ = tx.send(true);
    let res = tokio::time::timeout(Duration::from_secs(5), daemon)
        .await
        .expect("daemon shutdown timed out")
        .unwrap();
    assert!(res.is_ok(), "{res:?}");
}

async fn fetch_telemetry(addr: std::net::SocketAddr) -> Result<TelemetrySnapshot, String> {
    let mut stream = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    stream
        .write_all(b"GET /telemetry HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .await
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    let (_, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "missing HTTP separator".to_owned())?;
    serde_json::from_str(body).map_err(|e| e.to_string())
}
