use super::*;

fn history(len: usize) -> Vec<Bar> {
    (0..len)
        .map(|i| {
            let open = 50.0 + (i * 3 % 11) as f64;
            Bar {
                time: i as i64 * 60,
                open,
                high: open + 2.,
                low: open - 2.,
                close: open - 1.,
                volume: i as f64,
            }
        })
        .collect()
}

#[test]
fn replay_freezes_source_and_hides_later_events() {
    let mut bars = history(80);
    let mut replay = Replay::new(&bars);
    replay.end = 21;
    bars[0].close = 500.;
    assert_eq!(replay.visible().len(), 21);
    assert_eq!(replay.visible()[0].close, 49.);
    assert_eq!(marker_index(replay.visible(), 1200, true), Some(20));
    assert_eq!(marker_index(replay.visible(), 1201, true), None);
    assert_eq!(marker_index(&bars, -1, false), None);
    assert_eq!(marker_index(&bars, 95, false), Some(1));
}

#[test]
fn alerts_are_one_shot_and_scoped_to_the_instrument() {
    let mut charts = Charts::default();
    charts.arm("BTC", 41., 40.);
    charts.arm("BTC", 39., 40.);
    charts.watch("ETH", 44.);
    charts.watch("BTC", 40.);
    assert_eq!(charts.take_alert(), None);
    charts.watch("BTC", 41.);
    charts.watch("BTC", 42.);
    assert!(charts.take_alert().unwrap().contains("BTC"));
    assert_eq!(charts.take_alert(), None);
    charts.watch("BTC", 38.);
    assert!(charts.take_alert().is_some());
}

#[test]
fn view_stays_bounded_when_history_shrinks() {
    let mut view = View {
        count: 50,
        offset: 280.,
    };
    assert_eq!(view.range(500).len(), 50);
    assert_eq!(view.range(14), 0..14);
    assert_eq!(view.range(0), 0..0);
}

fn desk(bars: Vec<Bar>) -> Desk {
    let mut desk = Desk::preview();
    desk.page = crate::Page::Markets;
    desk.prefs.pair = "BTC/GBP".into();
    desk.prefs.interval = "5m".into();
    desk.charts.select("BTC/GBP", "5m");
    desk.bars = bars;
    desk
}

fn runtime(app: Desk, size: (f32, f32), dark: bool) -> rune::Runtime<Desk> {
    let mut rt = rune::Runtime::new(
        app,
        |s, cx| rune::col().w_full().h_full().child(s.markets(cx)),
        size,
        rune::Env::new(dark, 1.),
    );
    rt.frame(0.);
    rt
}

fn press(rt: &mut rune::Runtime<Desk>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("cannot find {key}"));
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
}

#[test]
fn chart_draws_all_modes_and_handles_no_data() {
    for style in STYLES {
        for size in [0, 1, 60] {
            let mut app = desk(history(size));
            app.charts.plots[0].enabled = [true; STUDIES.len()];
            app.charts.plots[0].style = style;
            let rt = runtime(app, (1080., 760.), true);
            assert_eq!(rt.find("chart-empty").is_some(), size == 0);
            assert_eq!(rt.find("chart-close").is_some(), size > 0);
            assert!(!rt.instances().is_empty());
            assert_eq!(
                rt.state.charts.studies[0]
                    .borrow()
                    .values(Study::Volume)
                    .len(),
                size
            );
        }
    }
}

#[test]
fn plotted_indicators_match_engine_and_ignore_future_bars() {
    use ballast_engine::indicators::{self, OhlcBar};
    use rust_decimal::{prelude::ToPrimitive, Decimal};
    let bars = history(100);
    let prices: Vec<_> = bars
        .iter()
        .map(|b| Decimal::try_from(b.close).unwrap())
        .collect();
    let ohlc: Vec<_> = bars
        .iter()
        .map(|b| OhlcBar {
            high: Decimal::try_from(b.high).unwrap(),
            low: Decimal::try_from(b.low).unwrap(),
            close: Decimal::try_from(b.close).unwrap(),
        })
        .collect();
    let mut cache = Studies::default();
    cache.update(&bars, [true; STUDIES.len()]);
    for n in [31, 47, 100] {
        for (study, result) in [
            (Study::Ema, indicators::ema(&prices[..n], 20)),
            (Study::Rsi, indicators::rsi(&prices[..n], 14)),
            (Study::Atr, indicators::atr(&ohlc[..n], 14)),
            (Study::Adx, indicators::adx(&ohlc[..n], 14)),
            (
                Study::Bollinger,
                indicators::bollinger(&prices[..n], 20, Decimal::TWO).map(|b| b.upper),
            ),
            (
                Study::Donchian,
                indicators::donchian(&ohlc[..n], 20).map(|b| b.upper),
            ),
        ] {
            let actual = cache.values(study)[n - 1][0];
            let expected = result.unwrap().to_f64().unwrap();
            assert!(
                (actual - expected).abs() < 1e-8,
                "{study:?} {actual} != {expected}"
            );
        }
    }
}

#[test]
fn zoom_before_data_arrives_does_not_leave_an_empty_plot() {
    let mut view = View::default();
    view.zoom(0, 0.75, 1.);
    assert_eq!(view.range(80), 0..80);
}

#[test]
fn replay_does_not_reveal_alerts_for_later_prices() {
    let bars = history(20);
    let mut charts = Charts {
        symbol: "BTC".into(),
        interval: "1m".into(),
        ..Default::default()
    };
    charts.arm("BTC", 52., 50.);
    charts.replay = Some(Replay::new(&bars));
    charts.watch("BTC", 54.);
    assert_eq!(charts.take_alert(), None);
    charts.replay = None;
    charts.watch("BTC", 54.);
    assert!(charts.take_alert().is_some());
}

#[test]
fn zero_volume_and_new_day_reset_vwap() {
    let mut bars = history(4);
    bars[3].time = 86400;
    let mut cache = Studies::default();
    cache.update(&bars, [true; STUDIES.len()]);
    let vwap = cache.values(Study::Vwap);
    let b = &bars[3];
    assert!(vwap[0][0].is_nan());
    assert!((vwap[3][0] - (b.high + b.low + b.close) / 3.).abs() < 1e-10);
}

#[test]
fn stale_candles_cannot_trigger_an_alert_from_a_newer_quote() {
    let mut app = desk(history(10));
    app.charts.watch("BTC/GBP", 80.);
    app.charts.arm("BTC/GBP", 70., 80.);
    let mut rt = runtime(app, (1080., 760.), true);
    let charts = &mut rt.state.charts;
    assert_eq!(charts.take_alert(), None);
    charts.watch("BTC/GBP", 69.);
    assert!(charts.take_alert().is_some());
}

#[test]
fn chart_mesh_is_finite_on_narrow_and_wide_views_in_both_themes() {
    for size in [(375., 640.), (1260., 810.)] {
        for dark in [false, true] {
            let bars = history(120);
            let mut app = desk(bars.clone());
            app.prefs.theme = "System".to_string();
            app.charts.replay = Some(Replay::new(&bars));
            app.charts.plots[0].style = Style::Area;
            app.charts.plots[0].enabled = [true; STUDIES.len()];
            app.charts.drawings = [Tool::Level, Tool::Trend, Tool::Measure, Tool::Fib]
                .into_iter()
                .map(|tool| Drawing {
                    tool,
                    a: Anchor {
                        time: bars[3].time,
                        price: bars[3].open,
                    },
                    b: Anchor {
                        time: bars[32].time,
                        price: bars[32].close,
                    },
                })
                .collect();
            let rt = runtime(app, size, dark);
            let elements = rt.elements();
            let [x, _, width, height] = elements
                .iter()
                .find(|el| el.key.as_deref() == Some("chart-canvas"))
                .unwrap()
                .rect;
            assert!(x >= 0. && x + width <= size.0 + 1. && height >= 200.);
            for key in [
                "chart-replay",
                "chart-draw",
                "chart-indicators",
                "chart-snapshot",
                "chart-fit",
                "chart-play",
            ] {
                let (x, _) = rt.find(key).unwrap();
                assert!(x > 0. && x < size.0, "{key} at {x}");
            }
            assert!(!rt.instances().is_empty());
            assert!(rt
                .instances()
                .iter()
                .all(|it| it.rect.iter().all(|n| n.is_finite())));
        }
    }
}

#[test]
fn layout_round_trips_without_replay_alerts_or_prices() {
    let mut charts = Charts::default();
    charts.view.count = 24;
    charts.window_size = [1200., 710.];
    charts.detached = true;
    charts.plots[0].style = Style::Ohlc;
    charts.plots[1].enabled[Study::Rsi as usize] = true;
    charts.plots[1].previous = true;
    charts.arm("BTC", 140., 100.);
    charts.watch("BTC", 100.);
    charts.replay = Some(Replay::new(&history(120)));
    let json = serde_json::to_string(&charts.layout()).unwrap();
    let mut restored = Charts::default();
    restored.reset(serde_json::from_str(&json).unwrap());
    assert_eq!(restored.view.count, 24);
    assert_eq!(restored.window_size, [1200., 710.]);
    assert!(restored.detached && restored.plots[1].previous);
    assert_eq!(restored.plots[0].style, Style::Ohlc);
    assert!(restored.plots[1].enabled[Study::Rsi as usize]);
    assert!(restored.alerts.is_empty() && restored.quotes.is_empty());
    assert!(!restored.replaying());
    assert!(!json.contains("BTC") && !json.contains("140"));
}

#[test]
fn comparison_uses_only_the_preceding_range_and_no_future_data() {
    let mut bars = history(120);
    let expected = prior_curve(&bars[..60], 30..60).unwrap();
    assert_eq!(expected.len(), 30);
    assert!((expected[0] - bars[0].close * bars[30].open / bars[0].open).abs() < 1e-8);
    assert!(prior_curve(&bars, 29..60).is_none());
    bars[60].close = 1e9;
    assert_eq!(expected, prior_curve(&bars, 30..60).unwrap());
}

fn workstation(app: Desk, size: (f32, f32)) -> rune::Runtime<Desk> {
    let spec = rune::AppSpec {
        poll: Some(Desk::poll),
        ..rune::AppSpec::without_init("Ballast", size, Desk::view)
    };
    let mut rt = spec
        .with_state(app)
        .headless_runtime(size, rune::Env::new(true, 1.));
    rt.frame(0.);
    rt
}

#[test]
fn both_rune_windows_use_the_same_replay_prefix_and_hide_newer_quotes() {
    let mut app = desk(history(120));
    app.snap["telemetry"]["markets"][0]["last"] = serde_json::json!("975314.18");
    app.charts.watch("BTC/GBP", 975314.18);
    let mut rt = workstation(app, (1320., 860.));
    press(&mut rt, "chart-replay");
    press(&mut rt, "chart-compare");
    let hides_quote = |rt: &rune::Runtime<Desk>| {
        assert!(!rt
            .elements()
            .iter()
            .filter_map(|e| e.text.as_ref())
            .any(|v| v.contains("975314")));
    };
    hides_quote(&rt);
    assert!(rt.find("chart-quote").is_none());
    assert_eq!(rt.shared_window_keys(), ["ballast-chart-comparison"]);
    rt.with_window("ballast-chart-comparison", |w| {
        w.frame(0.);
        hides_quote(w);
        assert!(w.find("comparison-canvas").is_some());
        press(w, "comparison-prior");
        press(w, "comparison-fit");
    })
    .unwrap();
    rt.frame(1. / 60.);
    assert!(rt.state.charts.plots[1].previous && !rt.state.charts.plots[0].previous);
    assert_eq!(rt.state.charts.view.range(60), 30..60);
    assert_eq!(
        rt.state.charts.studies[0]
            .borrow()
            .values(Study::Volume)
            .len(),
        60
    );
    assert_eq!(
        rt.state.charts.studies[1].borrow().values(Study::Rsi).len(),
        60
    );
}

#[test]
fn comparison_resizes_and_closes_without_closing_markets() {
    let mut rt = workstation(desk(history(120)), (780., 560.));
    press(&mut rt, "chart-compare");
    rt.with_window("ballast-chart-comparison", |w| {
        for size in [(370., 310.), (1200., 710.), (830., 470.)] {
            w.set_viewport(size, 1.);
            w.frame(0.);
            assert!(w.find("comparison-canvas").is_some());
            let (x, y) = w.find("comparison-close").unwrap();
            assert!(x < size.0 && y < size.1);
        }
    })
    .unwrap();
    let mut tx = rune::Tx::default();
    let mut placement = rune::WindowPlacement {
        content_size: (1660, 940),
        scale: 2.,
        ..Default::default()
    };
    rt.state.chart_placement(placement, &mut tx);
    assert_eq!(rt.state.charts.window_size, [830., 470.]);
    placement.maximized = true;
    placement.content_size = (2400, 1800);
    rt.state.chart_placement(placement, &mut tx);
    assert_eq!(rt.state.charts.window_size, [830., 470.]);
    assert!(rt.request_close_window("ballast-chart-comparison"));
    rt.frame(1. / 60.);
    assert!(rt.shared_window_keys().is_empty());
    assert!(!rt.state.charts.detached);
    assert_eq!(rt.state.page, crate::Page::Markets);
    assert_eq!(rt.state.bars.len(), 120);
    assert!(!rt.window_closed());
}

#[test]
fn wheel_pinch_drag_and_fit_work_through_rune_input() {
    let mut rt = runtime(desk(history(240)), (950., 710.), true);
    let (x, y) = rt.find("chart-canvas").unwrap();
    rt.wheel_event(rune::WheelEvent::new(0., 30.).at(x, y));
    rt.frame(0.02);
    let zoomed = rt.state.charts.view.count;
    assert!(zoomed < 100);
    rt.magnify_event(rune::MagnifyEvent::new(0.15).at(x, y));
    rt.frame(0.02);
    assert!(rt.state.charts.view.count < zoomed);
    let start = rt.state.charts.view.offset;
    rt.pointer_down(x, y);
    rt.pointer_move(x + 50., y);
    rt.pointer_up(x + 50., y);
    rt.frame(0.02);
    assert!(rt.state.charts.view.offset > start);
    press(&mut rt, "chart-fit");
    assert_eq!(rt.state.charts.view.range(240), 0..240);
    press(&mut rt, "chart-latest");
    assert_eq!(rt.state.charts.view.range(240), 140..240);
}

#[test]
fn rune_controls_keep_drawing_anchors_and_replay_isolated() {
    let mut rt = runtime(desk(history(240)), (1100., 760.), true);
    press(&mut rt, "chart-draw");
    press(&mut rt, "draw-trend");
    let (x, y) = rt.find("chart-canvas").unwrap();
    for x in [x - 45., x + 45.] {
        rt.pointer_move(x, y - 80.);
        rt.pointer_down(x, y - 80.);
        rt.pointer_up(x, y - 80.);
        rt.frame(0.02);
    }
    assert_eq!(rt.state.charts.drawings.len(), 1);
    press(&mut rt, "chart-replay");
    assert!(rt.state.charts.drawings.is_empty());
    assert_eq!(rt.state.charts.replay.as_ref().unwrap().end, 120);
    press(&mut rt, "chart-next");
    assert_eq!(rt.state.charts.replay.as_ref().unwrap().end, 121);
    press(&mut rt, "chart-play");
    let due = rt.state.charts.replay.as_ref().unwrap().next_step.unwrap();
    let mut tx = rune::Tx::default();
    assert!(!rt.state.charts.poll(due - 0.01, &mut tx));
    assert!(rt.state.charts.poll(due, &mut tx));
    assert_eq!(rt.state.charts.replay.as_ref().unwrap().end, 122);
    press(&mut rt, "chart-period-1h");
    assert!(!rt.state.charts.replaying());
    assert_eq!(rt.state.prefs.interval, "1h");
}

#[test]
fn alerts_are_armed_and_removed_from_the_rune_panel() {
    let mut app = desk(history(50));
    app.charts.watch("BTC/GBP", 60.);
    let mut rt = runtime(app, (960., 700.), true);
    press(&mut rt, "chart-alerts");
    press(&mut rt, "alert-target");
    rt.paste("70");
    rt.frame(0.02);
    press(&mut rt, "alert-arm");
    let alert = rt.state.charts.alerts.first().expect("new alert");
    assert!(alert.above);
    assert_eq!(alert.at, 70.);
    press(&mut rt, "alert-remove-0");
    assert!(rt.state.charts.alerts.is_empty());
}

#[test]
fn invalid_or_replayed_targets_are_never_armed() {
    let mut charts = Charts::default();
    for price in [f64::NAN, f64::INFINITY, -2., 0., 10.] {
        charts.arm("BTC", price, 10.);
        charts.arm("BTC", 10., price);
    }
    charts.replay = Some(Replay::new(&history(4)));
    charts.arm("BTC", 9., 10.);
    assert!(charts.alerts.is_empty());
}

#[test]
fn indicator_menu_fits_short_windows_and_updates_the_selected_pane() {
    let mut rt = runtime(desk(history(150)), (780., 560.), true);
    press(&mut rt, "chart-indicators");
    let [_, y, _, h] = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("chart-menu"))
        .unwrap()
        .rect;
    assert!(
        h > 100. && y + h <= 560.,
        "menu extends from {y} to {}",
        y + h
    );
    assert!(!rt.state.charts.plots[0].enabled[Study::Sma as usize]);
    press(&mut rt, "study-1");
    assert!(rt.state.charts.plots[0].enabled[Study::Sma as usize]);
    assert!(!rt.state.charts.plots[1].enabled[Study::Sma as usize]);
    assert_eq!(
        rt.state.charts.studies[0].borrow().values(Study::Sma).len(),
        150
    );
}

#[test]
fn new_session_keeps_the_window_attachment_but_discards_market_state() {
    let mut charts = Charts::default();
    let bars = history(40);
    charts.select("BTC", "5m");
    charts.detached = true;
    charts.window_open = true;
    charts.watch("BTC", 70.);
    charts.arm("BTC", 60., 70.);
    charts.toggle_replay(&bars);
    charts.reset(charts.layout());
    assert!(charts.detached && charts.window_open);
    assert!(charts.alerts.is_empty() && charts.quotes.is_empty() && !charts.replaying());
    let mut tx = Tx::default();
    charts.suspend(&mut tx);
    charts.suspend(&mut tx);
    assert!(charts.detached && !charts.window_open);
    charts.poll(0., &mut tx);
    assert!(charts.window_open);
}

#[test]
fn shared_time_cursor_and_navigation_use_only_disclosed_bars() {
    let mut app = desk(history(480));
    app.charts.toggle_replay(&app.bars);
    let mut rt = runtime(app, (1080., 740.), true);
    let canvas = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("chart-canvas"))
        .unwrap()
        .rect;
    let [x, y, w, h] = canvas;
    rt.pointer_move(x + 0.4 * w, y + 0.4 * h);
    rt.frame(0.02);
    let time = rt.state.charts.crosshair[0].unwrap();
    assert!(time <= 239 * 60);
    rt.pointer_down(x + 22., y + h - 28.);
    rt.pointer_up(x + 22., y + h - 28.);
    rt.frame(0.02);
    assert_eq!(rt.state.charts.view.range(240), 0..100);
    let timeline = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("chart-timeline"))
        .unwrap()
        .rect;
    let [tx, ty, _, _] = timeline;
    rt.pointer_down(tx + 0.01, ty + 12.);
    rt.pointer_up(tx + 0.01, ty + 12.);
    rt.frame(0.02);
    assert_eq!(rt.state.charts.replay.as_ref().unwrap().end, 1);
    assert_eq!(
        rt.state.charts.studies[0]
            .borrow()
            .values(Study::Volume)
            .len(),
        1
    );
}

#[test]
fn compact_controls_and_comparison_fit_the_workstation_viewports() {
    let mut app = desk(history(220));
    app.charts.window_size = [370., 310.];
    let mut rt = workstation(app, (780., 560.));
    press(&mut rt, "chart-replay");
    let status = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("status-bar"))
        .unwrap()
        .rect;
    let bounds = |rt: &rune::Runtime<Desk>, key: &str| {
        let [_, y, _, h] = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap()
            .rect;
        y + h
    };
    assert!(bounds(&rt, "chart-canvas") < status[1]);
    press(&mut rt, "chart-compare");
    rt.with_window("ballast-chart-comparison", |w| {
        w.frame(0.);
        assert!(bounds(w, "comparison-canvas") <= 310.);
    })
    .unwrap();
    press(&mut rt, "chart-indicators");
    assert!(bounds(&rt, "chart-menu") < status[1]);
}

#[test]
fn bars_only_market_can_trigger_alerts_but_newer_quotes_take_precedence() {
    let mut app = desk(history(10));
    app.charts.arm("BTC/GBP", 70., 80.);
    app.charts.candles(&app.bars);
    assert!(app.charts.take_alert().is_some());
    app.charts.watch("BTC/GBP", 80.);
    app.charts.arm("BTC/GBP", 70., 80.);
    app.charts.candles(&app.bars);
    assert!(app.charts.take_alert().is_none());
}

#[test]
fn removing_an_alert_that_fired_does_not_remove_its_neighbour() {
    let mut app = desk(history(120));
    app.charts.watch("BTC/GBP", 55.);
    app.charts.arm("BTC/GBP", 60., 55.);
    app.charts.arm("BTC/GBP", 70., 55.);
    let mut rt = runtime(app, (1080., 700.), true);
    press(&mut rt, "chart-alerts");
    let (x, y) = rt.find("alert-remove-0").unwrap();
    rt.pointer_down(x, y);
    rt.state.charts.watch("BTC/GBP", 65.);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert_eq!(rt.state.charts.alerts.len(), 1);
    assert_eq!(rt.state.charts.alerts[0].at, 70.);
}
