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

#[test]
fn chart_draws_all_modes_and_handles_no_data() {
    let ctx = egui::Context::default();
    let mut charts = Charts {
        plots: [
            Plot {
                enabled: [true; STUDIES.len()],
                ..Default::default()
            },
            Plot::comparison(),
        ],
        ..Charts::default()
    };
    for style in STYLES {
        charts.plots[0].style = style;
        for size in [0, 1, 60] {
            let bars = history(size);
            let output = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    charts.show(ui, "BTC", "1m", &bars, &[]);
                });
            });
            assert!(!output.shapes.is_empty());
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
        replay: Some(Replay::new(&bars)),
        ..Default::default()
    };
    charts.arm("BTC", 52., 50.);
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
    let mut charts = Charts::default();
    charts.watch("BTC", 80.);
    charts.arm("BTC", 70., 80.);
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            charts.show(ui, "BTC", "1m", &history(10), &[]);
        });
    });
    assert_eq!(charts.take_alert(), None);
    charts.watch("BTC", 69.);
    assert!(charts.take_alert().is_some());
}

#[test]
fn chart_mesh_is_finite_on_narrow_and_wide_views_in_both_themes() {
    let bars = history(120);
    let ctx = egui::Context::default();
    let mut charts = Charts {
        symbol: "BTC".into(),
        interval: "5m".into(),
        replay: Some(Replay::new(&bars)),
        plots: [
            Plot {
                style: Style::Area,
                enabled: [true; STUDIES.len()],
                ..Default::default()
            },
            Plot::comparison(),
        ],
        drawings: [Tool::Level, Tool::Trend, Tool::Measure, Tool::Fib]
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
            .collect(),
        ..Default::default()
    };
    for size in [vec2(375., 640.), vec2(1260., 810.)] {
        for theme in [egui::Visuals::dark(), egui::Visuals::light()] {
            ctx.set_visuals(theme);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                ..Default::default()
            };
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| charts.show(ui, "BTC", "5m", &bars, &[]));
            });
            let primitives = ctx.tessellate(out.shapes, out.pixels_per_point);
            assert!(!primitives.is_empty());
            for item in primitives {
                if let egui::epaint::Primitive::Mesh(mesh) = item.primitive {
                    assert!(mesh.vertices.iter().all(|v| v.pos.is_finite()));
                }
            }
        }
    }
}

#[test]
fn layout_round_trips_without_replay_alerts_or_prices() {
    let ctx = egui::Context::default();
    ctx.set_embed_viewports(true);
    let mut charts = Charts::default();
    charts.view.count = 24;
    charts.window_size = [1200., 710.];
    charts.detached = true;
    charts.plots[0].style = Style::Ohlc;
    charts.plots[1].enabled[Study::Rsi as usize] = true;
    charts.plots[1].previous = true;
    charts.arm("BTC", 140., 100.);
    charts.save_layout(&ctx);
    let mut restored = Charts::default();
    restored.restore_layout(&ctx);
    assert_eq!(restored.view.count, 24);
    assert_eq!(restored.window_size, [1200., 710.]);
    assert!(restored.detached && restored.plots[1].previous);
    assert_eq!(restored.plots[0].style, Style::Ohlc);
    assert!(restored.plots[1].enabled[Study::Rsi as usize]);
    assert!(restored.alerts.is_empty() && restored.quotes.is_empty());
    assert!(!restored.replaying());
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

#[test]
fn embedded_comparison_uses_the_same_replay_prefix() {
    let ctx = egui::Context::default();
    ctx.set_embed_viewports(true);
    let bars = history(120);
    let mut charts = Charts {
        symbol: "BTC".into(),
        interval: "1h".into(),
        detached: true,
        replay: Some(Replay::new(&bars)),
        ..Default::default()
    };
    let _ = ctx.run(Default::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| charts.show(ui, "BTC", "1h", &bars, &[]));
    });
    assert_eq!(charts.studies[0].values(Study::Volume).len(), 60);
    assert_eq!(charts.studies[1].values(Study::Rsi).len(), 60);
}

#[test]
fn immediate_viewport_resizes_and_closes_without_closing_markets() {
    // Isolate egui’s thread-local renderer from the test runner.
    std::thread::spawn(|| {
        use egui::{Context, RawInput, ViewportEvent, ViewportId, ViewportInfo};
        let ctx = Context::default();
        ctx.set_embed_viewports(false);
        let close = std::rc::Rc::new(std::cell::Cell::new(false));
        let request = close.clone();
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(830., 470.));
        Context::set_immediate_viewport_renderer(move |ctx, mut child| {
            let mut input = RawInput {
                viewport_id: ViewportId::from_hash_of("ballast.chart.comparison"),
                screen_rect: Some(rect),
                ..Default::default()
            };
            let mut view = ViewportInfo {
                inner_rect: Some(rect),
                parent: Some(ViewportId::ROOT),
                ..Default::default()
            };
            if request.get() {
                view.events.push(ViewportEvent::Close);
            }
            input.viewports.insert(input.viewport_id, view);
            let _ = ctx.run(input, |ctx| (child.viewport_ui_cb)(ctx));
        });
        let mut charts = Charts {
            detached: true,
            ..Default::default()
        };
        let bars = history(120);
        for closing in [false, true] {
            close.set(closing);
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| charts.show(ui, "BTC", "1h", &bars, &[]));
            });
            assert_eq!(charts.detached, !closing);
            assert_eq!(charts.window_size, [830., 470.]);
            assert_eq!(charts.studies[0].values(Study::Volume).len(), 120);
        }
    })
    .join()
    .unwrap();
}
