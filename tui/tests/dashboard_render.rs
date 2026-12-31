use ballast_tui::app::{poll_once, App};
use ballast_tui::health::HealthUrl;
use ballast_tui::render::{render_plain, render_ui};
use ballast_tui::state::ViewState;
use ballast_tui::theme::{ColorDepth, Theme};
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Terminal;
use std::process::Command;
use std::time::Duration;

mod common;

const HEALTH_LIVE: &str = include_str!("fixtures/health_live.json");

fn fixture_state() -> (ViewState, tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dashboard.sqlite");
    common::create_dashboard_fixture_db(&db);
    let (addr, server) = common::serve_once(HEALTH_LIVE);
    let url = HealthUrl::parse(&format!("http://{addr}/health")).unwrap();
    let outcome = poll_once(&db, &url);
    server.join().unwrap();
    let mut state = ViewState::new();
    state.apply_poll(&outcome);
    assert!(
        state.ledger_loaded,
        "ledger must load: {:?}",
        state.ledger_error
    );
    assert!(
        state.health_reachable,
        "health must load: {:?}",
        state.health_reason
    );
    (state, dir, db)
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let area = buffer.area;
    let mut lines = Vec::new();
    for y in 0..area.height {
        let mut line = String::new();
        for x in 0..area.width {
            if let Some(cell) = buffer.cell((x, y)) {
                line.push_str(cell.symbol());
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn render_text(state: &ViewState, width: u16, height: u16) -> String {
    let theme = Theme::from_depth(ColorDepth::Mono);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| render_ui(frame, state, &theme))
        .unwrap();
    buffer_text(&terminal)
}

#[test]
fn fixture_ledger_and_health_drive_every_dashboard_pane() {
    let (state, _dir, db) = fixture_state();
    let before = std::fs::read(&db).unwrap();

    let plain = render_plain(&state);
    for expected in [
        "mode=paper",
        "kill_switch_engaged=false",
        "kill_switch_reason=\"operator cleared for paper validation\"",
        "feed=fresh",
        "health_status=ok",
        "feed_latency_ms=42",
        "open_paper_orders=2",
        "stuck_orders=0",
        "selected_account=all",
        "daily_net_pnl_gbp=4.644321",
        "cumulative_net_pnl_gbp=7.794321",
        "equity_gbp=2008.644321",
        "cash_gbp=2006.894321",
        "exposure_gbp=1.750000",
        "equity_curve_scaled=0,0,8",
        "equity_curve_glyphs=▁▁█",
        "accounts=2",
        "account=strategy_a strategy_id=trend_breakout starting_equity_gbp=1000.00 cash_gbp=1012.104321",
        "account=strategy_b strategy_id=range_mean_reversion starting_equity_gbp=1000.00 cash_gbp=994.79",
        "position=account=strategy_a symbol=BTC/GBP quantity=0.001 avg_entry_price=50000.25 updated_at_utc=2026-12-14T10:00:01Z",
        "position=account=strategy_b symbol=ETH/GBP quantity=0.02 avg_entry_price=2000.50 updated_at_utc=2026-12-14T11:00:02Z",
        "working_order=account=strategy_a order_id=ord-a-open symbol=BTC/GBP side=buy",
        "working_order=account=strategy_b order_id=ord-b-partial symbol=ETH/GBP side=buy",
        "order=order_id=ord-a-filled account=strategy_a created_at_utc=2026-12-14T10:00:00Z symbol=BTC/GBP side=buy",
        "order=order_id=ord-b-filled account=strategy_b created_at_utc=2026-12-14T11:00:00Z symbol=ETH/GBP side=sell",
        "fill=fill_id=fill-a-1 order_id=ord-a-filled account=strategy_a filled_at_utc=2026-12-14T10:00:01Z symbol=BTC/GBP side=buy quantity=0.001 price=50000.25 gbp_value=50.00025 gbp_fx_rate=1 gbp_fx_source=native_gbp fee_amount=0.12 fee_asset=GBP",
        "fill=fill_id=fill-b-1 order_id=ord-b-filled account=strategy_b filled_at_utc=2026-12-14T11:00:02Z symbol=ETH/GBP side=sell quantity=0.02 price=2000.50 gbp_value=40.01 gbp_fx_rate=1 gbp_fx_source=native_gbp fee_amount=0.08 fee_asset=GBP",
        "fills=2",
        "regime=BTC/GBP Trend",
        "regime=ETH/GBP Range",
        "regime=SOL/GBP Illiquid",
        "kind=signal",
        "kind=risk_rejection",
        "kind=order",
        "kind=fill",
        "kind=kill_switch",
    ] {
        assert!(plain.contains(expected), "plain missing {expected:?}:\n{plain}");
    }
    assert!(
        !plain.contains("symbol=SOL/GBP quantity=0"),
        "zero-quantity position must not render as open: {plain}"
    );

    let screen = render_text(&state, 180, 50);
    for expected in [
        "Mode: paper",
        "Health: ok",
        "Feed: fresh",
        "Feed latency: 42 ms",
        "Open paper orders: 2",
        "Stuck orders: 0",
        "Fills: 2",
        "Kill switch: CLEAR",
        "operator cleared for paper validation",
        "Daily net PnL (GBP): 4.644321",
        "Cumulative net PnL (GBP): 7.794321",
        "Equity (GBP): 2008.644321",
        "Cash (GBP): 2006.894321",
        "Exposure (GBP): 1.750000",
        "Equity curve: ▁▁█",
        "Account: strategy_a",
        "cash_gbp=1012.104321",
        "BTC/GBP: Trend",
        "ETH/GBP: Range",
        "SOL/GBP: Illiquid",
        "strategy_a BTC/GBP qty=0.001 avg_entry_price=50000.25",
        "updated_at_utc=2026-12-14T10:00:01Z",
        "ord-a-open",
        "ord-b-partial",
        "fill-a-1",
        "fill-b-1",
        "gbp_value=50.00025",
        "gbp_fx_source=native_gbp",
        "fee_amount=0.12",
        "gbp_value=40.01",
        "fee_amount=0.08",
        "ord-a-filled",
        "ord-b-filled",
        "ETH/GBP sell exit",
        "cost_gate: expected move below cost gate",
        "kill_switch CLEAR:",
        "operator cleared for paper validation",
    ] {
        assert!(
            screen.contains(expected),
            "TUI missing {expected:?}:\n{screen}"
        );
    }
    assert!(
        !screen.contains("SOL/GBP qty=0"),
        "zero-quantity position must not render as open:\n{screen}"
    );
    assert_eq!(
        before,
        std::fs::read(&db).unwrap(),
        "TUI must not write the ledger"
    );
}

#[test]
fn account_switching_changes_pnl_and_blotter_without_leaking_other_account_rows() {
    let (mut state, _dir, _db) = fixture_state();
    let app_start = App::new(state.clone(), Duration::from_millis(1000));

    // Cycle with the account-switch key from the all-accounts view.
    let mut app = app_start;
    app.handle_key(KeyCode::Right, KeyModifiers::NONE);
    assert_eq!(app.state.selected_account.as_deref(), Some("strategy_a"));
    let a_screen = render_text(&app.state, 180, 50);
    for expected in [
        "account: strategy_a",
        "Daily net PnL (GBP): 7.454321",
        "Cumulative net PnL (GBP): 12.704321",
        "Equity (GBP): 1013.354321",
        "Cash (GBP): 1012.104321",
        "Exposure (GBP): 1.250000",
        "fill-a-1",
        "ord-a-open",
        "strategy_a BTC/GBP qty=0.001",
        "Fills: 1",
    ] {
        assert!(
            a_screen.contains(expected),
            "strategy_a view missing {expected:?}:\n{a_screen}"
        );
    }
    for forbidden in [
        "strategy_b",
        "fill-b-1",
        "ord-b-partial",
        "ETH/GBP qty=0.02",
        "-2.81",
    ] {
        assert!(
            !a_screen.contains(forbidden),
            "strategy_a view leaked {forbidden:?}:\n{a_screen}"
        );
    }

    app.handle_key(KeyCode::Right, KeyModifiers::NONE);
    assert_eq!(app.state.selected_account.as_deref(), Some("strategy_b"));
    let b_screen = render_text(&app.state, 180, 50);
    for expected in [
        "account: strategy_b",
        "Daily net PnL (GBP): -2.81",
        "Cumulative net PnL (GBP): -4.91",
        "Equity (GBP): 995.29",
        "Cash (GBP): 994.79",
        "Exposure (GBP): 0.50",
        "fill-b-1",
        "ord-b-partial",
        "Fills: 1",
    ] {
        assert!(
            b_screen.contains(expected),
            "strategy_b view missing {expected:?}:\n{b_screen}"
        );
    }
    for forbidden in [
        "strategy_a",
        "fill-a-1",
        "ord-a-open",
        "BTC/GBP qty=0.001",
        "7.454321",
    ] {
        assert!(
            !b_screen.contains(forbidden),
            "strategy_b view leaked {forbidden:?}:\n{b_screen}"
        );
    }
    // Global kill-switch audit row remains visible in an account view.
    assert!(b_screen.contains("kill_switch CLEAR"));

    app.handle_key(KeyCode::Right, KeyModifiers::NONE);
    assert_eq!(app.state.selected_account, None);
    let all_screen = render_text(&app.state, 180, 50);
    assert!(all_screen.contains("fill-a-1") && all_screen.contains("fill-b-1"));

    app.handle_key(KeyCode::Left, KeyModifiers::NONE);
    assert_eq!(app.state.selected_account.as_deref(), Some("strategy_b"));
    state.select_account(Some("strategy_b".to_owned()));
    let plain_b = render_plain(&state);
    assert!(plain_b.contains("selected_account=strategy_b"));
    assert!(plain_b.contains("daily_net_pnl_gbp=-2.81"));
    assert!(plain_b.contains("fill=fill_id=fill-b-1"));
    assert!(!plain_b.contains("strategy_a"));
    assert!(!plain_b.contains("fill-a-1"));
}

#[test]
fn plain_account_flag_switches_scope_and_preserves_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dashboard.sqlite");
    common::create_dashboard_fixture_db(&db);
    let before = std::fs::read(&db).unwrap();

    let (addr, server) = common::serve_once(HEALTH_LIVE);
    let output = Command::new(env!("CARGO_BIN_EXE_ballast-tui"))
        .args([
            "--plain",
            "--account",
            "strategy_a",
            "--db",
            db.to_str().unwrap(),
            "--health-url",
            &format!("http://{addr}/health"),
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("selected_account=strategy_a"), "{stdout}");
    assert!(stdout.contains("daily_net_pnl_gbp=7.454321"), "{stdout}");
    assert!(
        stdout.contains("cumulative_net_pnl_gbp=12.704321"),
        "{stdout}"
    );
    assert!(stdout.contains("fill=fill_id=fill-a-1"), "{stdout}");
    assert!(stdout.contains("regime=BTC/GBP Trend"), "{stdout}");
    assert!(!stdout.contains("strategy_b"), "{stdout}");
    assert!(!stdout.contains("fill-b-1"), "{stdout}");
    assert_eq!(
        before,
        std::fs::read(&db).unwrap(),
        "plain mode must not modify the ledger"
    );
}

#[test]
fn plain_and_tui_show_the_same_pnl_regime_and_kill_switch_facts() {
    let (state, _dir, _db) = fixture_state();
    let plain = render_plain(&state);
    let screen = render_text(&state, 180, 50);

    for (plain_key, tui_text) in [
        ("mode=paper", "Mode: paper"),
        ("kill_switch_engaged=false", "Kill switch: CLEAR"),
        (
            "kill_switch_reason=\"operator cleared for paper validation\"",
            "operator cleared for paper validation",
        ),
        (
            "daily_net_pnl_gbp=4.644321",
            "Daily net PnL (GBP): 4.644321",
        ),
        (
            "cumulative_net_pnl_gbp=7.794321",
            "Cumulative net PnL (GBP): 7.794321",
        ),
        ("regime=BTC/GBP Trend", "BTC/GBP: Trend"),
        ("regime=ETH/GBP Range", "ETH/GBP: Range"),
        ("regime=SOL/GBP Illiquid", "SOL/GBP: Illiquid"),
    ] {
        assert!(plain.contains(plain_key), "plain missing {plain_key}");
        assert!(
            screen.contains(tui_text),
            "TUI missing {tui_text}:\n{screen}"
        );
    }
}

#[test]
fn dashboard_fixture_decimals_stay_exact_text_and_integer_sparkline() {
    let health = HEALTH_LIVE;
    assert!(health.contains("\"feed_latency_ms\":42"));
    assert!(health.contains("\"regimes\":{\"BTC/GBP\":\"trend\",\"ETH/GBP\":\"range\"}"));

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dashboard.sqlite");
    common::create_dashboard_fixture_db(&db);
    let (addr, server) = common::serve_once(HEALTH_LIVE);
    let url = HealthUrl::parse(&format!("http://{addr}/health")).unwrap();
    let outcome = poll_once(&db, &url);
    server.join().unwrap();
    let mut state = ViewState::new();
    state.apply_poll(&outcome);
    // Decimal text is preserved end to end from SQLite through the UI state.
    let fill = state
        .recent_fills
        .iter()
        .find(|f| f.fill_id == "fill-a-1")
        .unwrap();
    assert_eq!(fill.gbp_value, "50.00025");
    assert_eq!(fill.price, "50000.25");
    assert_eq!(fill.quantity, "0.001");
    assert_eq!(fill.fee_amount, "0.12");
    assert_eq!(state.accounts[0].cash_gbp, "1012.104321");
    let curve = ballast_tui::dashboard::equity_curve(&state).unwrap();
    assert!(curve.scaled.iter().all(|level| *level <= 8));
    assert_eq!(curve.scaled, vec![0, 0, 8]);
}

#[test]
fn telemetry_populates_markets_table_candlestick_chart_and_navigation() {
    use ballast_tui::health::parse_telemetry_json;

    let (mut state, _dir, _db) = fixture_state();
    let telemetry_json = r#"{
        "venue": "kraken",
        "symbols": ["BTC/GBP", "ETH/GBP"],
        "updated_at_utc": "2026-12-15T13:00:00Z",
        "markets": [
            {
                "symbol": "BTC/GBP",
                "last": "64185.0",
                "bid": "64180.0",
                "ask": "64190.0",
                "spread_bps": "1.55",
                "regime": "trend",
                "adx": "28.4",
                "atr_bps": "14.2",
                "rsi": "54.1",
                "m5_bars": 2,
                "h1_bars": 1,
                "candles_m5": [
                    {"open_time_utc": "2026-12-15T12:50:00Z", "open": "64100", "high": "64200", "low": "64050", "close": "64150", "volume": "1.0"},
                    {"open_time_utc": "2026-12-15T12:55:00Z", "open": "64150", "high": "64210", "low": "64120", "close": "64185", "volume": "2.0"}
                ],
                "candles_h1": [
                    {"open_time_utc": "2026-12-15T12:00:00Z", "open": "64000", "high": "64210", "low": "63950", "close": "64185", "volume": "12.0"}
                ]
            },
            {
                "symbol": "ETH/GBP",
                "last": "2850.5",
                "bid": "2850.0",
                "ask": "2851.0",
                "spread_bps": "3.50",
                "regime": "range",
                "adx": "16.2",
                "atr_bps": "18.0",
                "rsi": "42.0",
                "m5_bars": 1,
                "h1_bars": 1,
                "candles_m5": [
                    {"open_time_utc": "2026-12-15T12:55:00Z", "open": "2860", "high": "2865", "low": "2845", "close": "2850.5", "volume": "5.0"}
                ],
                "candles_h1": []
            }
        ]
    }"#;
    state.apply_telemetry(Some(parse_telemetry_json(telemetry_json).unwrap()));

    let mut app = App::new(state, Duration::from_millis(1000));
    let screen1 = render_text(&app.state, 180, 50);
    for expected in [
        "kraken  2 pairs in scope",
        "markets in scope",
        "BTC/GBP",
        "ETH/GBP",
        "64185.0",
        "2850.5",
        "BTC/GBP 5m (2 bars)",
        "Bid 64180.0 Ask 64190.0",
    ] {
        assert!(
            screen1.contains(expected),
            "TUI v2 missing {expected:?}:\n{screen1}"
        );
    }

    // Down switches active pair to ETH/GBP; t toggles 5m -> 1h.
    app.handle_key(KeyCode::Down, KeyModifiers::NONE);
    let screen2 = render_text(&app.state, 180, 50);
    assert!(
        screen2.contains("ETH/GBP 5m (1 bars)"),
        "Down must switch chart to ETH/GBP:\n{screen2}"
    );
    app.handle_key(KeyCode::Char('t'), KeyModifiers::NONE);
    let screen3 = render_text(&app.state, 180, 50);
    assert!(
        screen3.contains("ETH/GBP 1h (0 bars)"),
        "t must toggle timeframe to 1h:\n{screen3}"
    );
}

#[test]
fn pixel_art_ballast_badge_renders_across_all_color_depths() {
    let (state, _dir, _db) = fixture_state();
    for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256, ColorDepth::Mono] {
        let theme = Theme::from_depth(depth);
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal
            .draw(|frame| render_ui(frame, &state, &theme))
            .unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("ballast"), "missing wordmark for {depth:?}");
        assert!(
            text.contains('▀') || text.contains('█'),
            "missing pixel-art emblem for {depth:?}"
        );
    }
}

#[test]
fn active_strategies_and_interactive_strategy_library_render_plain_english_guides() {
    let (state, _dir, _db) = fixture_state();
    let mut app = App::new(state, Duration::from_millis(1000));

    let dash = render_text(&app.state, 160, 48);
    assert!(
        dash.contains("active strategies  [s: library]"),
        "dashboard missing active strategies panel:\n{dash}"
    );
    assert!(
        dash.contains("Trend Breakout"),
        "missing Trend Breakout:\n{dash}"
    );
    assert!(
        dash.contains("Range Mean Reversion"),
        "missing Range Mean Reversion:\n{dash}"
    );

    // Press `s` to open Strategy Library.
    app.handle_key(KeyCode::Char('s'), KeyModifiers::NONE);
    assert_eq!(
        app.state.active_view,
        ballast_tui::ActiveView::StrategyLibrary
    );
    let lib1 = render_text(&app.state, 160, 48);
    for expected in [
        "strategy library",
        "how it works — Trend Breakout",
        "Overview",
        "When it buys",
        "When it exits",
        "Risk Guardrails",
    ] {
        assert!(
            lib1.contains(expected),
            "library missing {expected:?}:\n{lib1}"
        );
    }

    // Browse down to Range Mean Reversion and EMA Momentum.
    app.handle_key(KeyCode::Down, KeyModifiers::NONE);
    let lib2 = render_text(&app.state, 160, 48);
    assert!(
        lib2.contains("how it works — Range Mean Reversion"),
        "Down must advance strategy guide:\n{lib2}"
    );

    // Esc returns to Dashboard without quitting.
    app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
    assert!(!app.should_quit);
    assert_eq!(app.state.active_view, ballast_tui::ActiveView::Dashboard);
}

#[test]
fn fullscreen_chart_agent_brain_and_mouse_clicks_work_end_to_end() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let (mut state, _dir, _db) = fixture_state();
    let telemetry: ballast_tui::health::TelemetryReport = serde_json::from_str(
        r#"{
          "venue": "kraken",
          "symbols": ["BTC/GBP", "ETH/GBP"],
          "updated_at_utc": "2026-12-15T13:00:00Z",
          "markets": [
            {
              "symbol": "BTC/GBP",
              "last": "64185.0",
              "regime": "Trend",
              "m5_bars": 2,
              "h1_bars": 1,
              "candles_m5": [
                {"open_time_utc": "2026-12-15T12:50:00Z", "open": "64000", "high": "64150", "low": "63950", "close": "64100", "volume": "1.0"},
                {"open_time_utc": "2026-12-15T12:55:00Z", "open": "64100", "high": "64200", "low": "64050", "close": "64185", "volume": "1.2"}
              ],
              "candles_h1": []
            },
            {
              "symbol": "ETH/GBP",
              "last": "2850.5",
              "regime": "Range",
              "m5_bars": 1,
              "h1_bars": 0,
              "candles_m5": [
                {"open_time_utc": "2026-12-15T12:55:00Z", "open": "2840", "high": "2860", "low": "2835", "close": "2850.5", "volume": "5.0"}
              ],
              "candles_h1": []
            }
          ],
          "agent_brain": {
            "auto_steer_enabled": true,
            "local_model": {"mode":"local", "model":"offline-pilot", "action":"neutral", "latency_ms":72},
            "analyst_mode": "Built-in Market & News Analyst",
            "updated_at_utc": "2026-12-15T14:00:00Z",
            "fear_greed": {"value": 24, "classification": "Extreme Fear", "updated_utc": "1797292800"},
            "news_bias": "Bullish",
            "headlines": [
              {"published_utc": "Tue, 15 Dec 2026", "source": "CoinDesk", "title": "Bitcoin ETF inflows surge", "symbols": ["BTC"], "sentiment": "bullish"}
            ],
            "latest_decision": {
              "timestamp_utc": "2026-12-15T14:00:00Z",
              "source": "Built-in Market & News Analyst",
              "market_bias": "Bullish",
              "summary": "Balanced tape with bullish BTC news.",
              "news_takeaway": "1 bullish headline.",
              "regime_diagnosis": "1/2 Trend, 1/2 Range",
              "reasoning_steps": ["1. Macro & News: Bullish", "2. Tape: Mixed"],
              "recommended_slot_a": "trend_breakout",
              "recommended_slot_b": "range_mean_reversion",
              "action_taken": "Keeping current slots"
            },
            "recent_decisions": [
              {
                "timestamp_utc": "2026-12-15T14:00:00Z",
                "source": "Built-in Market & News Analyst",
                "market_bias": "Bullish",
                "summary": "Balanced tape with bullish BTC news.",
                "news_takeaway": "1 bullish headline.",
                "regime_diagnosis": "1/2 Trend, 1/2 Range",
                "reasoning_steps": ["1. Macro & News: Bullish", "2. Tape: Mixed"],
                "recommended_slot_a": "trend_breakout",
                "recommended_slot_b": "range_mean_reversion",
                "action_taken": "Keeping current slots"
              }
            ]
          }
        }"#,
    )
    .unwrap();
    state.apply_telemetry(Some(telemetry));
    let mut app = App::new(state, Duration::from_millis(1000));
    let theme = Theme::from_depth(ColorDepth::Mono);

    // Render Dashboard and capture LayoutMap.
    let mut terminal = Terminal::new(TestBackend::new(160, 48)).unwrap();
    terminal
        .draw(|frame| {
            app.layout = ballast_tui::render_ui_with_layout(frame, &app.state, &theme);
        })
        .unwrap();

    // Click the 2nd row in `markets in scope` to switch to ETH/GBP.
    let markets_rect = app.layout.markets_area.expect("markets_area registered");
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: markets_rect.x + 2,
        row: markets_rect.y + 3,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.state.selected_symbol_idx, 1);

    // Switch to Fullscreen Chart (`f`), toggle MACD (`7`), switch to `15m` (`t` -> H1, `t` -> M15).
    app.handle_key(KeyCode::Char('f'), KeyModifiers::NONE);
    assert_eq!(
        app.state.active_view,
        ballast_tui::ActiveView::FullscreenChart
    );
    app.handle_key(KeyCode::Char('7'), KeyModifiers::NONE);
    assert!(app.state.chart_indicators.macd);
    app.handle_key(KeyCode::Char('t'), KeyModifiers::NONE);
    app.handle_key(KeyCode::Char('t'), KeyModifiers::NONE);
    assert_eq!(app.state.chart_timeframe, ballast_tui::ChartTimeframe::M15);

    terminal
        .draw(|frame| {
            app.layout = ballast_tui::render_ui_with_layout(frame, &app.state, &theme);
        })
        .unwrap();
    let chart_screen = buffer_text(&terminal);
    assert!(chart_screen.contains("15m"), "{chart_screen}");
    assert!(chart_screen.contains("7 MACD"), "{chart_screen}");

    // Switch to Agent Brain (`g`).
    app.handle_key(KeyCode::Char('g'), KeyModifiers::NONE);
    assert_eq!(app.state.active_view, ballast_tui::ActiveView::AgentBrain);
    terminal
        .draw(|frame| {
            app.layout = ballast_tui::render_ui_with_layout(frame, &app.state, &theme);
        })
        .unwrap();
    let agent_screen = buffer_text(&terminal);
    assert!(
        agent_screen.contains("Bitcoin ETF inflows surge"),
        "{agent_screen}"
    );
    assert!(
        agent_screen.contains("SHADOWS ON")
            && agent_screen.contains("offline-pilot")
            && agent_screen.contains("72 ms"),
        "{agent_screen}"
    );
    assert!(agent_screen.contains("Extreme Fear"), "{agent_screen}");
}
