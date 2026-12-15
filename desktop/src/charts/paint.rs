use super::*;
use egui::{Align2, FontId, Painter, Shape, Stroke, StrokeKind};

struct Ink {
    base: Color32,
    panel: Color32,
    grid: Color32,
    text: Color32,
    muted: Color32,
    brass: Color32,
    up: Color32,
    down: Color32,
    blue: Color32,
    lilac: Color32,
}

impl Ink {
    fn new(dark: bool) -> Self {
        use egui::Color32 as C;
        if dark {
            Self {
                base: C::from_rgb(12, 20, 28),
                panel: C::from_rgb(20, 33, 45),
                grid: C::from_rgb(37, 55, 70),
                text: C::from_rgb(233, 238, 242),
                muted: C::from_rgb(148, 170, 188),
                brass: C::from_rgb(208, 174, 112),
                up: C::from_rgb(85, 181, 155),
                down: C::from_rgb(223, 121, 107),
                blue: C::from_rgb(114, 174, 226),
                lilac: C::from_rgb(188, 160, 222),
            }
        } else {
            Self {
                base: C::from_rgb(249, 251, 252),
                panel: C::from_rgb(232, 239, 244),
                grid: C::from_rgb(211, 222, 230),
                text: C::from_rgb(12, 20, 28),
                muted: C::from_rgb(76, 99, 118),
                brass: C::from_rgb(144, 99, 28),
                up: C::from_rgb(12, 126, 97),
                down: C::from_rgb(183, 64, 51),
                blue: C::from_rgb(43, 100, 156),
                lilac: C::from_rgb(128, 82, 164),
            }
        }
    }

    fn direction(&self, b: &Bar) -> Color32 {
        if b.close >= b.open {
            self.up
        } else {
            self.down
        }
    }

    fn study(&self, s: Study) -> Color32 {
        match s {
            Study::Ema | Study::Atr => self.brass,
            Study::Sma | Study::Macd => self.blue,
            Study::Donchian | Study::Adx => self.up,
            Study::Vwap => self.down,
            Study::Bollinger | Study::Rsi => self.lilac,
            Study::Volume => self.muted,
        }
    }
}

struct Axis {
    rect: Rect,
    start: usize,
    step: f32,
}

impl Axis {
    fn x(&self, i: usize) -> f32 {
        self.rect.left() + (i as f32 - self.start as f32 + 0.5) * self.step
    }
    fn index(&self, x: f32, len: usize) -> usize {
        self.start + (((x - self.rect.left()) / self.step) as usize).min(len - 1)
    }
}

#[derive(Clone, Copy)]
struct Scale {
    min: f64,
    max: f64,
    rect: Rect,
}

impl Scale {
    fn new(rect: Rect, values: impl Iterator<Item = f64>) -> Self {
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        for n in values.filter(|n| n.is_finite()) {
            min = min.min(n);
            max = max.max(n);
        }
        if min > max {
            min = 0.;
            max = 1.;
        }
        let pad = if min == max {
            (max.abs() * 0.001).max(1e-8)
        } else {
            (max - min) * 0.08
        };
        Self {
            rect,
            min: min - pad,
            max: max + pad,
        }
    }

    fn y(&self, n: f64) -> f32 {
        self.rect.bottom() - self.rect.height() * ((n - self.min) / (self.max - self.min)) as f32
    }

    fn price(&self, y: f32) -> f64 {
        self.min + (self.max - self.min) * f64::from((self.rect.bottom() - y) / self.rect.height())
    }

    fn format(&self, n: f64) -> String {
        let digits = (2. - (self.max - self.min).log10().floor()).clamp(2., 10.) as usize;
        format!("{n:.digits$}")
    }
}

fn dashed(p: &Painter, a: Pos2, b: Pos2, color: Color32) {
    p.extend(Shape::dashed_line(
        &[a, b],
        Stroke::new(1.0_f32, color),
        4.,
        4.,
    ));
}

fn horizontal(p: &Painter, rect: Rect, y: f32, color: Color32) {
    p.line_segment([pos2(rect.left(), y), pos2(rect.right(), y)], (1., color));
}

fn text(p: &Painter, pos: Pos2, align: Align2, label: impl ToString, color: Color32) -> Rect {
    p.text(pos, align, label, FontId::monospace(11.), color)
}

fn tag(p: &Painter, at: Pos2, label: String, fill: Color32, ink: Color32) {
    let galley = p.layout_no_wrap(label, FontId::monospace(11.), ink);
    p.rect_filled(
        Rect::from_center_size(at, galley.size() + vec2(10., 5.)),
        3.,
        fill,
    );
    p.galley(at - galley.size() / 2., galley, ink);
}

fn compact(n: f64) -> String {
    if n.abs() >= 1e9 {
        format!("{:.2}B", n / 1e9)
    } else if n.abs() >= 1e6 {
        format!("{:.2}M", n / 1e6)
    } else if n.abs() >= 1e3 {
        format!("{:.2}k", n / 1e3)
    } else if n.abs() > 0. && n.abs() < 0.01 {
        format!("{n:.2e}")
    } else {
        format!("{n:.2}")
    }
}

impl Charts {
    pub(super) fn canvas(
        &mut self,
        ui: &Ui,
        response: egui::Response,
        bars: &[Bar],
        markers: &[Marker],
        pane: usize,
        replay: bool,
    ) {
        let settings = self.plots[pane];
        let active: Vec<_> = STUDIES
            .into_iter()
            .filter(|s| settings.enabled[*s as usize])
            .collect();
        let studies = &self.studies[pane];
        let ink = Ink::new(ui.visuals().dark_mode);
        let rect = response.rect;
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 5., ink.base);
        let axis_width = if rect.width() > 510. { 94. } else { 74. };
        let left = rect.left() + 10.;
        let right = rect.right() - axis_width;
        let overview = settings.overview && rect.height() > 325. && bars.len() > 1;
        let bottom = rect.bottom() - if overview { 67. } else { 26. };
        let mut plot = Rect::from_min_max(pos2(left, rect.top() + 41.), pos2(right, bottom));
        let secondary = active.iter().filter(|s| !s.overlay()).count();
        let pane_h = (plot.height() * 0.19)
            .min(plot.height() * 0.55 / secondary.max(1) as f32)
            .min(110.);
        let all = plot;
        plot.max.y -= pane_h * secondary as f32;
        let nav = Rect::from_min_max(pos2(left, bottom + 26.), pos2(right, rect.bottom() - 6.));
        let pointer = response
            .hover_pos()
            .or_else(|| response.interact_pointer_pos());
        let inside = pointer.filter(|pos| all.contains(*pos));
        if let Some(pos) = inside {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            let focus = (pos.x - left) / all.width();
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
            if scroll.y != 0. || pinch != 1. {
                self.view
                    .zoom(bars.len(), (-scroll.y * 0.006).exp() / pinch, focus);
            }
            let step = all.width() / self.view.count.min(bars.len()).max(1) as f32;
            self.view.offset += (response.drag_delta().x + scroll.x) / step;
            if response.double_clicked() {
                self.view = View::default();
            }
        }
        if let Some(pos) = pointer.filter(|pos| overview && nav.contains(*pos)) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
            if response.dragged() || response.clicked() {
                let center = (nav.right() - pos.x) / nav.width() * bars.len() as f32;
                self.view.offset = center - self.view.count as f32 / 2.;
            }
        }
        let range = self.view.range(bars.len());
        let shown = &bars[range.clone()];
        let axis = Axis {
            rect: plot,
            start: range.start,
            step: plot.width() / shown.len() as f32,
        };
        let local = inside.map(|pos| axis.index(pos.x, shown.len()));
        self.crosshair[pane] = local.map(|i| bars[i].time);
        let linked = self.crosshair[1 - pane]
            .and_then(|time| bars.binary_search_by_key(&time, |bar| bar.time).ok())
            .filter(|i| range.contains(i));
        let index = local.or(linked).unwrap_or(range.end - 1);
        let prior = if settings.previous {
            prior_curve(bars, range.clone())
        } else {
            None
        };
        let overlays = active.iter().copied().filter(|s| s.overlay());
        let extras = overlays
            .clone()
            .flat_map(|s| studies.values(s)[range.clone()].iter().flatten().copied());
        let scale = Scale::new(
            plot,
            shown
                .iter()
                .flat_map(|b| [b.low, b.high])
                .chain(extras)
                .chain(prior.iter().flatten().copied()),
        );
        let right_x = (rect.right() + right) / 2.;
        let c = &bars[index];
        let top = pos2(left, rect.top() + 13.);
        let mut x = top.x;
        let header = p.with_clip_rect(Rect::from_min_max(
            rect.min,
            pos2(rect.right() - 5., plot.top()),
        ));
        for (key, value) in [("O", c.open), ("H", c.high), ("L", c.low), ("C", c.close)] {
            x = text(&header, pos2(x, top.y), Align2::LEFT_CENTER, key, ink.muted).right() + 5.;
            x = text(
                &header,
                pos2(x, top.y),
                Align2::LEFT_CENTER,
                scale.format(value),
                ink.direction(c),
            )
            .right()
                + 13.;
        }
        if c.open > 0. {
            text(
                &header,
                pos2(x, top.y),
                Align2::LEFT_CENTER,
                format!("{:+.2}%", 100. * (c.close / c.open - 1.)),
                ink.direction(c),
            );
        }
        if rect.right() - x > 230. {
            text(
                &header,
                pos2(rect.right() - 10., top.y),
                Align2::RIGHT_CENTER,
                timestamp(c.time, "%d %b %Y  %H:%M UTC"),
                ink.muted,
            );
        }
        x = left;
        if settings.previous {
            let label = if let Some(values) = prior.as_ref() {
                let change = 100. * (values[index - range.start] / shown[0].open - 1.);
                format!("Prior {} bars  {change:+.2}%  ·  rebased", range.len())
            } else {
                "Pan or zoom for a full prior period".to_owned()
            };
            x = text(
                &header,
                pos2(x, top.y + 18.),
                Align2::LEFT_CENTER,
                label,
                ink.blue,
            )
            .right()
                + 17.;
        }
        for s in overlays.clone() {
            let value = studies.values(s)[index][0];
            let label = if !value.is_finite() {
                format!("{}  …", s.title())
            } else if matches!(s, Study::Bollinger | Study::Donchian) {
                s.title().to_owned()
            } else {
                format!("{}  {}", s.title(), scale.format(value))
            };
            x = text(
                &header,
                pos2(x, top.y + 18.),
                Align2::LEFT_CENTER,
                label,
                ink.study(s),
            )
            .right()
                + 17.;
        }

        paint_grid(&p, &axis, scale, shown, all, &ink);
        let price = p.with_clip_rect(plot);
        paint_prices(&price, &axis, scale, shown, settings.style, &ink);
        if let Some(values) = prior {
            let points: Vec<_> = values
                .iter()
                .enumerate()
                .map(|(i, value)| pos2(axis.x(range.start + i), scale.y(*value)))
                .collect();
            if points.len() > 1 {
                price.extend(Shape::dashed_line(
                    &points,
                    Stroke::new(1.6_f32, ink.blue),
                    6.,
                    3.,
                ));
            }
            price.circle_filled(points[index - range.start], 3., ink.blue);
        }
        for s in overlays {
            let values = &studies.values(s)[range.clone()];
            series(&price, &axis, scale, values, 0, ink.study(s));
            if matches!(s, Study::Bollinger | Study::Donchian) {
                series(&price, &axis, scale, values, 1, ink.study(s));
                series(
                    &price,
                    &axis,
                    scale,
                    values,
                    2,
                    ink.study(s).gamma_multiply(0.55),
                );
            }
        }
        let latest = shown.last().unwrap();
        let y = scale.y(latest.close);
        dashed(
            &price,
            pos2(left, y),
            pos2(right, y),
            ink.direction(latest).gamma_multiply(0.72),
        );
        tag(
            &p,
            pos2(right_x, y),
            scale.format(latest.close),
            ink.direction(latest),
            ink.base,
        );
        if !replay {
            for alert in self.alerts.iter().filter(|a| a.symbol == self.symbol) {
                let y = scale.y(alert.at);
                if plot.y_range().contains(y) {
                    dashed(&price, pos2(left, y), pos2(right, y), ink.brass);
                    text(
                        &price,
                        pos2(left, y - 3.),
                        Align2::LEFT_BOTTOM,
                        format!("Alert {}", scale.format(alert.at)),
                        ink.brass,
                    );
                }
            }
        }

        let mut pane = plot.bottom();
        for s in active.iter().copied().filter(|s| !s.overlay()) {
            let panel = Rect::from_min_max(pos2(left, pane), pos2(right, pane + pane_h));
            paint_study(
                &p,
                &axis,
                panel,
                s,
                &studies.values(s)[range.clone()],
                shown,
                index - range.start,
                &ink,
            );
            pane += pane_h;
        }
        if overview {
            paint_overview(&p, nav, bars, range.clone(), &ink);
        }
        if inside.is_some() || linked.is_some() {
            let x = axis.x(index);
            dashed(&p, pos2(x, all.top()), pos2(x, bottom), ink.muted);
            if let Some(pos) = inside {
                dashed(&p, pos2(left, pos.y), pos2(right, pos.y), ink.muted);
                if plot.contains(pos) {
                    tag(
                        &p,
                        pos2(right_x, pos.y),
                        scale.format(scale.price(pos.y)),
                        ink.text,
                        ink.base,
                    );
                }
            } else {
                price.circle_filled(pos2(x, scale.y(c.close)), 3., ink.text);
            }
            let tx = if plot.width() <= 118. {
                plot.center().x
            } else {
                x.clamp(left + 59., right - 59.)
            };
            tag(
                &p,
                pos2(tx, bottom + 12.),
                timestamp(c.time, "%d %b %H:%M"),
                ink.text,
                ink.base,
            );
        }
        let point = inside.filter(|pos| plot.contains(*pos)).map(|pos| Anchor {
            time: c.time,
            price: scale.price(pos.y),
        });
        if let Some(a) = point.filter(|_| self.tool != Tool::Cursor && response.clicked()) {
            if self.tool == Tool::Level || self.anchor.is_some() {
                self.drawings.push(Drawing {
                    tool: self.tool,
                    a: self.anchor.take().unwrap_or(a),
                    b: a,
                });
                self.tool = Tool::Cursor;
            } else {
                self.anchor = Some(a);
            }
        }
        let preview = self.anchor.zip(point).map(|(a, b)| Drawing {
            tool: self.tool,
            a,
            b,
        });
        for drawing in self.drawings.iter().copied().chain(preview) {
            paint_drawing(&price, &axis, scale, bars, drawing, &ink);
        }
        if settings.events {
            let mut hovered = Vec::new();
            for marker in markers {
                let Some(i) = marker_index(bars, marker.time, replay).filter(|i| range.contains(i))
                else {
                    continue;
                };
                let point = pos2(axis.x(i), plot.bottom() - 10.);
                let hot = inside.is_some_and(|m| m.distance(point) < 10.);
                price.circle_filled(point, if hot { 7. } else { 5. }, ink.brass);
                price.circle_filled(point, 2., ink.base);
                if hot {
                    hovered.push(marker);
                }
            }
            if !hovered.is_empty() {
                response.on_hover_ui_at_pointer(|ui| {
                    ui.set_max_width(300.);
                    let count = hovered.len();
                    for event in hovered.iter().take(4) {
                        ui.strong(&event.label);
                        ui.weak(timestamp(event.time, "%d %b %Y %H:%M:%S UTC"));
                        ui.label(&event.detail);
                    }
                    if count > 4 {
                        ui.weak(format!("{} more events here", count - 4));
                    }
                });
            }
        }
    }
}

fn paint_grid(p: &Painter, axis: &Axis, scale: Scale, bars: &[Bar], all: Rect, ink: &Ink) {
    let plot = axis.rect;
    let n = (plot.height() / 48.).round().clamp(1., 10.) as usize;
    let raw = (scale.max - scale.min) / n as f64;
    let pow = 10f64.powf(raw.log10().floor());
    let step = [1., 2., 2.5, 5., 10.]
        .into_iter()
        .map(|x| x * pow)
        .find(|x| *x >= raw)
        .unwrap_or(raw);
    let low = (scale.min / step).ceil() * step;
    for i in 0..=n {
        let tick = low + i as f64 * step;
        if tick > scale.max {
            break;
        }
        let y = scale.y(tick);
        horizontal(p, plot, y, ink.grid);
        text(
            p,
            pos2(plot.right() + 9., y),
            Align2::LEFT_CENTER,
            scale.format(tick),
            ink.muted,
        );
    }
    let span = bars.last().unwrap().time.saturating_sub(bars[0].time);
    let (format, space) = if span >= 86400 * 120 {
        ("%b %Y", 94.)
    } else if span >= 86400 * 5 {
        ("%d %b", 84.)
    } else if span >= 86400 {
        ("%d %b %H:%M", 114.)
    } else {
        ("%H:%M", 75.)
    };
    let every = ((space / axis.step).ceil() as usize).max(1);
    for (i, b) in bars.iter().enumerate().step_by(every) {
        let x = axis.x(axis.start + i);
        p.line_segment([pos2(x, all.top()), pos2(x, all.bottom())], (1., ink.grid));
        if x + space * 0.45 < plot.right() {
            let align = if x - space * 0.45 < plot.left() {
                Align2::LEFT_CENTER
            } else {
                Align2::CENTER_CENTER
            };
            text(
                p,
                pos2(x, all.bottom() + 12.),
                align,
                timestamp(b.time, format),
                ink.muted,
            );
        }
    }
    p.line_segment([plot.right_top(), all.right_bottom()], (1., ink.grid));
    text(
        p,
        pos2(plot.right() + 9., all.bottom() + 12.),
        Align2::LEFT_CENTER,
        "UTC",
        ink.muted,
    );
}

fn paint_prices(p: &Painter, axis: &Axis, scale: Scale, bars: &[Bar], style: Style, ink: &Ink) {
    let half = (axis.step * 0.34).clamp(0.5, 16.);
    if matches!(style, Style::Line | Style::Area) {
        let points: Vec<_> = bars
            .iter()
            .enumerate()
            .map(|(i, b)| pos2(axis.x(axis.start + i), scale.y(b.close)))
            .collect();
        if style == Style::Area {
            let mut mesh = egui::Mesh::default();
            for (i, &pt) in points.iter().enumerate() {
                mesh.colored_vertex(pt, ink.up.linear_multiply(0.35));
                mesh.colored_vertex(
                    pos2(pt.x, scale.rect.bottom()),
                    ink.up.linear_multiply(0.02),
                );
                let j = i as u32 * 2;
                if i > 0 {
                    mesh.add_triangle(j - 2, j - 1, j);
                    mesh.add_triangle(j, j - 1, j + 1);
                }
            }
            p.add(Shape::mesh(mesh));
        }
        p.circle_filled(*points.last().unwrap(), 3., ink.up);
        p.add(Shape::line(points, Stroke::new(1.8_f32, ink.up)));
        return;
    }
    for (i, bar) in bars.iter().enumerate() {
        let x = axis.x(axis.start + i);
        let color = ink.direction(bar);
        let open = scale.y(bar.open);
        let close = scale.y(bar.close);
        p.line_segment(
            [pos2(x, scale.y(bar.high)), pos2(x, scale.y(bar.low))],
            (1., color),
        );
        if style == Style::Ohlc {
            p.line_segment([pos2(x - half, open), pos2(x, open)], (1.5, color));
            p.line_segment([pos2(x, close), pos2(x + half, close)], (1.5, color));
        } else {
            let body = Rect::from_center_size(
                pos2(x, (open + close) / 2.),
                vec2(half * 2., (close - open).abs().max(1.)),
            );
            p.rect_filled(body, 0.5, color);
        }
    }
}

fn series(
    p: &Painter,
    axis: &Axis,
    scale: Scale,
    values: &[[f64; 3]],
    slot: usize,
    color: Color32,
) {
    let mut points = Vec::with_capacity(values.len());
    for (i, v) in values.iter().enumerate() {
        if v[slot].is_finite() {
            points.push(pos2(axis.x(axis.start + i), scale.y(v[slot])));
        } else if !points.is_empty() {
            p.add(Shape::line(
                std::mem::take(&mut points),
                Stroke::new(1.35_f32, color),
            ));
        }
    }
    if points.len() == 1 {
        p.circle_filled(points[0], 2., color);
    } else if !points.is_empty() {
        p.add(Shape::line(points, Stroke::new(1.35_f32, color)));
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_study(
    p: &Painter,
    axis: &Axis,
    rect: Rect,
    s: Study,
    values: &[[f64; 3]],
    bars: &[Bar],
    idx: usize,
    ink: &Ink,
) {
    let color = ink.study(s);
    let panel = p.with_clip_rect(rect);
    let mut scale = Scale::new(rect, values.iter().flatten().copied().chain([0.]));
    horizontal(p, rect, rect.top(), ink.grid);
    if matches!(s, Study::Rsi | Study::Adx) {
        scale.min = 0.;
        scale.max = 100.;
    }
    if s == Study::Rsi {
        let band = Rect::from_min_max(
            pos2(rect.left(), scale.y(70.)),
            pos2(rect.right(), scale.y(30.)),
        );
        panel.rect_filled(band, 0., color.linear_multiply(0.08));
        for y in [band.top(), band.bottom()] {
            dashed(
                &panel,
                pos2(rect.left(), y),
                pos2(rect.right(), y),
                ink.grid,
            );
        }
    }
    if matches!(s, Study::Volume | Study::Macd) {
        let slot = if s == Study::Macd { 2 } else { 0 };
        for (i, v) in values.iter().enumerate() {
            let n = v[slot];
            if n.is_finite() && n != 0. {
                let x = axis.x(axis.start + i);
                let half = (axis.step * 0.35).clamp(0.5, 16.);
                let color = if s == Study::Volume {
                    ink.direction(&bars[i])
                } else if n > 0. {
                    ink.up
                } else {
                    ink.down
                };
                panel.rect_filled(
                    Rect::from_two_pos(pos2(x - half, scale.y(n)), pos2(x + half, scale.y(0.))),
                    0.,
                    color.linear_multiply(0.62),
                );
            }
        }
    }
    if s != Study::Volume {
        series(&panel, axis, scale, values, 0, color);
    }
    if s == Study::Macd {
        series(&panel, axis, scale, values, 1, ink.brass);
    }
    let n = values[idx][0];
    let label = if n.is_finite() {
        compact(n)
    } else {
        "…".into()
    };
    if rect.height() > 16. {
        text(
            &panel,
            rect.left_top() + vec2(2., 3.),
            Align2::LEFT_TOP,
            s.title(),
            ink.text,
        );
        text(
            p,
            rect.right_center() + vec2(9., 0.),
            Align2::LEFT_CENTER,
            label,
            color,
        );
    }
}

fn paint_overview(p: &Painter, rect: Rect, bars: &[Bar], range: Range<usize>, ink: &Ink) {
    p.rect_filled(rect, 3., ink.panel);
    let scale = Scale::new(rect, bars.iter().map(|b| b.close));
    let x = |i: usize| rect.left() + rect.width() * i as f32 / bars.len() as f32;
    let points = bars
        .iter()
        .enumerate()
        .map(|(i, b)| pos2(x(i), scale.y(b.close)))
        .collect();
    p.add(Shape::line(points, Stroke::new(1.0_f32, ink.muted)));
    let selected = Rect::from_min_max(
        pos2(x(range.start), rect.top()),
        pos2(x(range.end), rect.bottom()),
    );
    p.rect_filled(selected, 3., ink.brass.linear_multiply(0.13));
    p.rect_stroke(selected, 3., (1., ink.brass), StrokeKind::Inside);
    for x in [selected.left(), selected.right()] {
        p.rect_filled(
            Rect::from_center_size(pos2(x, rect.center().y), vec2(3., 14.)),
            1.,
            ink.brass,
        );
    }
    text(
        p,
        rect.right_center() + vec2(9., 0.),
        Align2::LEFT_CENTER,
        format!("{} bars", range.len()),
        ink.muted,
    );
}

fn paint_drawing(p: &Painter, axis: &Axis, scale: Scale, bars: &[Bar], d: Drawing, ink: &Ink) {
    let project = |anchor: Anchor| {
        let index = bars.binary_search_by_key(&anchor.time, |b| b.time).ok()?;
        Some((index, pos2(axis.x(index), scale.y(anchor.price))))
    };
    let (Some((start, a)), Some((end, b))) = (project(d.a), project(d.b)) else {
        return;
    };
    let stroke = Stroke::new(1.5_f32, ink.brass);
    match d.tool {
        Tool::Cursor => return,
        Tool::Level => {
            horizontal(p, axis.rect, a.y, ink.brass);
            text(
                p,
                pos2(axis.rect.left() + 4., a.y - 2.),
                Align2::LEFT_BOTTOM,
                scale.format(d.a.price),
                ink.brass,
            );
        }
        Tool::Trend => {
            p.line_segment([a, b], stroke);
        }
        Tool::Measure => {
            let bounds = Rect::from_two_pos(a, b);
            p.rect_filled(bounds, 1., ink.blue.linear_multiply(0.14));
            p.rect_stroke(bounds, 1., (1., ink.blue), StrokeKind::Inside);
            if d.a.price != 0. {
                tag(
                    p,
                    bounds.center(),
                    format!(
                        "{:+.2}% · {} bars",
                        100. * (d.b.price / d.a.price - 1.),
                        end.abs_diff(start)
                    ),
                    ink.blue,
                    ink.base,
                );
            }
        }
        Tool::Fib => {
            let bounds = Rect::from_two_pos(a, b);
            for t in [0., 0.236, 0.382, 0.5, 0.618, 0.786, 1.] {
                let n = d.b.price + (d.a.price - d.b.price) * t;
                let y = scale.y(n);
                horizontal(p, bounds, y, ink.brass);
                text(
                    p,
                    pos2(bounds.left() + 2., y - 2.),
                    Align2::LEFT_BOTTOM,
                    format!("{:.1}%  {}", t * 100., scale.format(n)),
                    ink.brass,
                );
            }
        }
    }
    for pt in [a, b] {
        p.circle_filled(pt, 3., ink.brass);
    }
}
