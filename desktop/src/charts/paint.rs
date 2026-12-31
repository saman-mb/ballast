//! A chart is a single Rune vector canvas with native text and hit testing.
//! Both windows receive only the currently disclosed historical prefix.
use super::*;
use rune::{canvas, LineCap, Shape, ShapeGradient};

type Pt = [f32; 2];

#[derive(Clone, Copy)]
pub(super) struct Rect {
    pub x: f32,
    y: f32,
    pub w: f32,
    h: f32,
}

impl Rect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    fn between(a: Pt, b: Pt) -> Self {
        Self::new(
            a[0].min(b[0]),
            a[1].min(b[1]),
            (a[0] - b[0]).abs(),
            (a[1] - b[1]).abs(),
        )
    }
    pub(super) fn right(self) -> f32 {
        self.x + self.w
    }
    fn bottom(self) -> f32 {
        self.y + self.h
    }
    fn center(self) -> Pt {
        [self.x + self.w / 2., self.y + self.h / 2.]
    }
    pub(super) fn contains(self, [x, y]: Pt) -> bool {
        x >= self.x && y >= self.y && x <= self.right() && y <= self.bottom()
    }
    fn bounds(self) -> [f32; 4] {
        [self.x, self.y, self.w, self.h]
    }
}

#[derive(Clone, Copy)]
struct Axis {
    rect: Rect,
    start: usize,
    step: f32,
}
impl Axis {
    fn x(self, i: usize) -> f32 {
        self.rect.x + (i as f32 - self.start as f32 + 0.5) * self.step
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
        self.rect.bottom() - self.rect.h * ((n - self.min) / (self.max - self.min)) as f32
    }

    fn price(&self, y: f32) -> f64 {
        self.min + (self.max - self.min) * f64::from((self.rect.bottom() - y) / self.rect.h)
    }

    fn format(&self, n: f64) -> String {
        let digits = (2. - (self.max - self.min).log10().floor()).clamp(2., 10.) as usize;
        format!("{n:.digits$}")
    }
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

#[derive(Clone, Copy)]
pub(super) struct Geometry {
    pub pane: usize,
    pub all: Rect,
    pub nav: Option<Rect>,
    scale: Scale,
}

impl Geometry {
    pub(super) fn index(self, pos: Pt, mut view: View, len: usize) -> Option<usize> {
        if !self.all.contains(pos) || len == 0 {
            return None;
        }
        let range = view.range(len);
        let column = ((pos[0] - self.all.x) / self.all.w * range.len() as f32) as usize;
        Some((range.start + column).min(range.end - 1))
    }

    pub(super) fn anchor(self, pos: Pt, view: View, bars: &[Bar]) -> Option<Anchor> {
        if !self.scale.rect.contains(pos) {
            return None;
        }
        let i = self.index(pos, view, bars.len())?;
        Some(Anchor {
            time: bars[i].time,
            price: self.scale.price(pos[1]),
        })
    }
}

/// Native text sits over a single batched shape. The price layer clips drawings
/// separately so a panned trend line cannot overlap the legend or oscillators.
#[derive(Default)]
struct Layer {
    shape: Shape,
    labels: Vec<El>,
}

impl Layer {
    fn segment(&mut self, a: Pt, b: Pt, width: f32, color: Color) {
        self.shape = std::mem::take(&mut self.shape).segment(a, b, width, LineCap::Butt, color);
    }
    fn horizontal(&mut self, rect: Rect, y: f32, color: Color) {
        self.segment([rect.x, y], [rect.right(), y], 1., color);
    }
    fn dashed(&mut self, a: Pt, b: Pt, color: Color) {
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let length = dx.hypot(dy);
        if length < 0.1 || !length.is_finite() {
            return;
        }
        let point = |d: f32| [a[0] + dx * d / length, a[1] + dy * d / length];
        for t in (0..length.ceil() as usize).step_by(8) {
            self.segment(
                point(t as f32),
                point((t as f32 + 4.).min(length)),
                1.,
                color,
            );
        }
    }
    fn fill(&mut self, rect: Rect, radius: f32, color: Color) {
        self.shape = std::mem::take(&mut self.shape).rounded_rect(rect.bounds(), radius, color);
    }
    fn border(&mut self, r: Rect, color: Color) {
        self.stroke(
            vec![
                [r.x, r.y],
                [r.right(), r.y],
                [r.right(), r.bottom()],
                [r.x, r.bottom()],
                [r.x, r.y],
            ],
            1.,
            color,
        );
    }
    fn stroke(&mut self, points: Vec<Pt>, width: f32, color: Color) {
        if let [p] = points.as_slice() {
            self.dot(*p, 2., color);
        } else {
            self.shape = std::mem::take(&mut self.shape).stroke(points, width, color);
        }
    }
    fn dot(&mut self, [x, y]: Pt, r: f32, color: Color) {
        self.fill(Rect::new(x - r, y - r, 2. * r, 2. * r), r, color);
    }
    fn label(&mut self, x: f32, y: f32, value: impl Into<String>, color: Color) {
        self.labels.push(caption(value, color).absolute(x, y - 7.));
    }
    fn tag(&mut self, [x, y]: Pt, width: f32, value: impl Into<String>, bg: Color, fg: Color) {
        self.labels.push(
            row()
                .absolute(x - width / 2., y - 10.)
                .size(width, 20.)
                .center()
                .radius(4.)
                .fill(bg)
                .child(figure(value, 11.5, fg).truncate()),
        );
    }
    fn clipped(self, r: Rect, size: [f32; 2]) -> El {
        el().absolute(r.x, r.y)
            .size(r.w, r.h)
            .clip_rounded(0.)
            .child(
                canvas(self.shape)
                    .absolute(-r.x, -r.y)
                    .size(size[0], size[1])
                    .children(self.labels),
            )
    }
}

fn caption(value: impl Into<String>, color: Color) -> El {
    text(value.into())
        .font(font(11.5, 500.).features("tnum").lh(14.))
        .color(color)
}

impl Ink {
    fn direction(self, b: &Bar) -> Color {
        if b.close >= b.open {
            self.up
        } else {
            self.down
        }
    }
    fn study(self, s: Study) -> Color {
        match s {
            Study::Ema | Study::Atr => self.gold,
            Study::Sma | Study::Macd => self.blue,
            Study::Donchian | Study::Adx => self.up,
            Study::Vwap => self.down,
            Study::Bollinger | Study::Rsi => {
                Color::srgb(if self.dark { 0xc6afff } else { 0x7756a4 })
            }
            Study::Volume => self.sub,
        }
    }
}

struct Chart<'a> {
    pane: usize,
    k: Ink,
    settings: Plot,
    bars: &'a [Bar],
    range: Range<usize>,
    studies: &'a Studies,
    prior: Option<Vec<f64>>,
    geometry: Geometry,
    axis: Axis,
    size: [f32; 2],
    panel_h: f32,
    index: usize,
    linked: bool,
    pointer: Option<Pt>,
}

impl Desk {
    pub(super) fn chart_canvas(&self, cx: &Cx<Self>, k: Ink, pane: usize, height: f32) -> El {
        let key = ["chart-canvas", "comparison-canvas"][pane];
        let width = cx
            .layout_size(key)
            .map_or(cx.window_width(), |size| size[0]);
        let bars = self.charts.visible(&self.bars);
        let mut studies = self.charts.studies[pane].borrow_mut();
        studies.update(bars, self.charts.plots[pane].enabled);
        let empty = bars.is_empty() || width < 190. || height < 156.;
        let el = if empty {
            let label = if bars.is_empty() {
                "No bars for this market and interval"
            } else {
                "Enlarge the chart to see prices"
            };
            col().center().child(
                k.empty(
                    label,
                    "Choose a different interval or wait for market data.",
                )
                .key("chart-empty"),
            )
        } else {
            let chart = Chart::new(&self.charts, &studies, bars, pane, k, [width, height]);
            chart.draw(&self.charts, &markers(&self.snap, &self.prefs.pair))
        };
        el.key(key)
            .w_full()
            .h(height)
            .fill(k.card)
            .radius(11.)
            .clip_rounded(11.)
            .border(1., k.rule)
    }
}

impl<'a> Chart<'a> {
    fn new(
        charts: &Charts,
        studies: &'a Studies,
        bars: &'a [Bar],
        pane: usize,
        k: Ink,
        size: [f32; 2],
    ) -> Self {
        let settings = charts.plots[pane];
        let mut view = charts.view;
        let range = view.range(bars.len());
        let [w, h] = size;
        let left = 14.;
        let axis_width = if w > 510. { 96. } else { 78. };
        let overview = settings.overview && h > 325. && bars.len() > 1;
        let bottom = h - if overview { 77. } else { 32. };
        let all = Rect::new(left, 62., w - axis_width - left, bottom - 62.);
        let nav = overview.then(|| Rect::new(left, bottom + 32., all.w, 33.));
        let secondary = settings.active().filter(|s| !s.overlay()).count();
        let panel_h = (all.h * 0.19)
            .min(all.h * 0.55 / secondary.max(1) as f32)
            .min(110.);
        let plot = Rect {
            h: all.h - panel_h * secondary as f32,
            ..all
        };
        let axis = Axis {
            rect: plot,
            start: range.start,
            step: plot.w / range.len() as f32,
        };
        let prior = settings
            .previous
            .then(|| prior_curve(bars, range.clone()))
            .flatten();
        let extras = settings
            .active()
            .filter(|s| s.overlay())
            .flat_map(|s| studies.values(s)[range.clone()].iter().flatten().copied());
        let scale = Scale::new(
            plot,
            bars[range.clone()]
                .iter()
                .flat_map(|b| [b.low, b.high])
                .chain(extras)
                .chain(prior.iter().flatten().copied()),
        );
        let geometry = Geometry {
            pane,
            all,
            nav,
            scale,
        };
        let pointer = charts.pointer[pane].filter(|p| all.contains(*p));
        let linked = charts.crosshair[1 - pane]
            .and_then(|time| bars.binary_search_by_key(&time, |b| b.time).ok())
            .filter(|i| range.contains(i));
        let index = pointer
            .and_then(|p| geometry.index(p, view, bars.len()))
            .or(linked)
            .unwrap_or(range.end - 1);
        Self {
            pane,
            k,
            settings,
            bars,
            range,
            studies,
            prior,
            geometry,
            axis,
            size,
            panel_h,
            index,
            linked: linked.is_some(),
            pointer,
        }
    }

    fn readout(&self) -> El {
        let c = &self.bars[self.index];
        let k = self.k;
        let scale = self.geometry.scale;
        let narrow = self.size[0] < 530.;
        let mut ohlc = line().gap(if narrow { 7. } else { 16. });
        for (key, n) in [("O", c.open), ("H", c.high), ("L", c.low), ("C", c.close)] {
            ohlc = ohlc.child(line().gap(4.).child(caption(key, k.sub)).child(figure(
                scale.format(n),
                12.,
                k.direction(c),
            )));
        }
        let mut legend = line().gap(if narrow { 10. } else { 15. });
        if c.open > 0. {
            let change = figure(
                format!("{:+.2}%", 100. * (c.close / c.open - 1.)),
                12.,
                k.direction(c),
            );
            if narrow {
                legend = legend.child(change);
            } else {
                ohlc = ohlc.child(change);
            }
        }
        let time = timestamp(
            c.time,
            if narrow {
                "%d %b %H:%M UTC"
            } else {
                "%d %b %Y   %H:%M UTC"
            },
        );
        if narrow {
            legend = legend.child(caption(&time, k.sub));
        }
        if self.settings.previous {
            let label = match &self.prior {
                Some(prior) => {
                    let change = 100.
                        * (prior[self.index - self.range.start] / self.bars[self.range.start].open
                            - 1.);
                    format!("Prior {} bars  {change:+.2}%  rebased", self.range.len())
                }
                None => "Pan or zoom for a full prior period".into(),
            };
            legend = legend.child(caption(label, k.blue));
        }
        for s in self.settings.active().filter(|s| s.overlay()) {
            let n = self.studies.values(s)[self.index][0];
            let label = if !n.is_finite() {
                format!("{}  …", s.title())
            } else if matches!(s, Study::Bollinger | Study::Donchian) {
                s.title().into()
            } else {
                let title = if s == Study::Vwap && self.size[0] < 950. {
                    "VWAP"
                } else {
                    s.title()
                };
                format!("{title}   {}", scale.format(n))
            };
            legend = legend.child(
                line()
                    .gap(6.)
                    .child(el().size(13., 2.).fill(k.study(s)))
                    .child(caption(label, k.study(s))),
            );
        }
        if self.size[0] > 780. {
            ohlc = ohlc.child(space()).child(caption(time, k.sub));
        } else if !narrow {
            legend = legend.child(space()).child(caption(time, k.sub));
        }
        let lines = |row: El| {
            el().w_full()
                .h(18.)
                .scroll_x()
                .scroll_edge_fade(12.)
                .child(row)
        };
        col()
            .absolute(14., 10.)
            .w(self.size[0] - 28.)
            .gap(3.)
            .child(lines(ohlc))
            .child(lines(legend))
    }

    fn cursor_label_x(&self) -> Option<f32> {
        if self.pointer.is_none() && !self.linked {
            return None;
        }
        let r = self.axis.rect;
        Some(if r.w < 116. {
            r.center()[0]
        } else {
            self.axis.x(self.index).clamp(r.x + 58., r.right() - 58.)
        })
    }

    fn draw(&self, charts: &Charts, markers: &[Marker]) -> El {
        let k = self.k;
        let axis = self.axis;
        let g = self.geometry;
        let area = axis.rect;
        let scale = g.scale;
        let shown = &self.bars[self.range.clone()];
        let mut bg = Layer::default();
        let mut price = Layer::default();
        self.grid(&mut bg);
        paint_prices(&mut price, axis, scale, shown, self.settings.style, k);
        if let Some(prior) = &self.prior {
            let points: Vec<_> = prior
                .iter()
                .enumerate()
                .map(|(i, v)| [axis.x(i + self.range.start), scale.y(*v)])
                .collect();
            for pair in points.windows(2) {
                price.dashed(pair[0], pair[1], k.blue);
            }
            price.dot(points[self.index - self.range.start], 3., k.blue);
        }
        for s in self.settings.active().filter(|s| s.overlay()) {
            let values = &self.studies.values(s)[self.range.clone()];
            series(&mut price, axis, scale, values, 0, k.study(s));
            if matches!(s, Study::Bollinger | Study::Donchian) {
                series(&mut price, axis, scale, values, 1, k.study(s));
                series(&mut price, axis, scale, values, 2, k.study(s).alpha(0.55));
            }
        }
        let latest = &shown[shown.len() - 1];
        let y = scale.y(latest.close);
        price.dashed(
            [area.x, y],
            [area.right(), y],
            k.direction(latest).alpha(0.76),
        );
        let label_width = self.size[0] - area.right() - 12.;
        let x = area.right() + label_width / 2. + 4.;
        let last = scale.format(latest.close);
        bg.labels.push(
            row()
                .key(["chart-close", "comparison-close-value"][self.pane])
                .absolute(x - label_width / 2., y - 10.)
                .size(label_width, 20.)
                .center()
                .radius(4.)
                .fill(k.direction(latest))
                .child(figure(last, 11.5, k.card).truncate()),
        );
        if !charts.replaying() {
            for alert in charts.alerts.iter().filter(|a| a.symbol == charts.symbol) {
                let y = scale.y(alert.at);
                if y >= area.y && y <= area.bottom() {
                    price.dashed([area.x, y], [area.right(), y], k.gold);
                    price.label(
                        area.x,
                        y - 10.,
                        format!("Alert {}", scale.format(alert.at)),
                        k.gold,
                    );
                }
            }
        }
        let mut top = area.bottom();
        for s in self.settings.active().filter(|s| !s.overlay()) {
            let rect = Rect::new(area.x, top, area.w, self.panel_h);
            self.study(&mut bg, rect, s);
            top += self.panel_h;
        }
        if let Some(nav) = g.nav {
            self.overview(&mut bg, nav);
        }
        if let Some(tx) = self.cursor_label_x() {
            let at = axis.x(self.index);
            bg.dashed([at, g.all.y], [at, g.all.bottom()], k.sub);
            if let Some([_, y]) = self.pointer {
                bg.dashed([area.x, y], [area.right(), y], k.sub);
                if y <= area.bottom() {
                    bg.tag(
                        [x, y],
                        label_width,
                        scale.format(scale.price(y)),
                        k.fg,
                        k.card,
                    );
                }
            } else {
                price.dot([at, scale.y(self.bars[self.index].close)], 3., k.fg);
            }
            bg.tag(
                [tx, g.all.bottom() + 14.],
                109.,
                timestamp(self.bars[self.index].time, "%d %b %H:%M"),
                k.fg,
                k.card,
            );
        }
        let point = self
            .pointer
            .and_then(|pos| g.anchor(pos, charts.view, self.bars));
        let preview = charts.anchor.zip(point).map(|(a, b)| Drawing {
            tool: charts.tool,
            a,
            b,
        });
        for d in charts.drawings.iter().copied().chain(preview) {
            self.drawing(&mut price, d);
        }
        let bar = &self.bars[self.index];
        let mut canvas = canvas(bg.shape)
            .role("img")
            .label(format!(
                "{} {} chart, {} bars. {} UTC. Open {}, high {}, low {}, close {}.",
                charts.symbol,charts.interval,self.range.len(),timestamp(bar.time,"%d %b %Y %H:%M"),
                scale.format(bar.open),scale.format(bar.high),scale.format(bar.low),scale.format(bar.close)
            ))
            .help("Drag or use left and right to pan. Scroll or use up and down to zoom. Double-click for the latest bars.")
            .children(bg.labels)
            .child(self.readout());
        let tip = self.events(&mut price, markers, charts.replaying());
        canvas = canvas.child(price.clipped(area, self.size));
        if let Some(tip) = tip {
            canvas = canvas.child(tip);
        }
        g.input(canvas, k, charts.pointer[self.pane])
    }

    fn grid(&self, p: &mut Layer) {
        let k = self.k;
        let axis = self.axis;
        let plot = axis.rect;
        let all = self.geometry.all;
        let scale = self.geometry.scale;
        let n = (plot.h / 52.).round().clamp(1., 10.) as usize;
        let raw = (scale.max - scale.min) / n as f64;
        let pow = 10f64.powf(raw.log10().floor());
        let step = [1., 2., 2.5, 5., 10.]
            .into_iter()
            .map(|x| x * pow)
            .find(|x| *x >= raw)
            .unwrap_or(raw);
        let low = (scale.min / step).ceil() * step;
        let bars = &self.bars[self.range.clone()];
        let latest = scale.y(bars[bars.len() - 1].close);
        for i in 0..=n {
            let tick = low + i as f64 * step;
            if tick > scale.max {
                break;
            }
            let y = scale.y(tick);
            p.horizontal(plot, y, k.rule.alpha(0.65));
            if (y - latest).abs() > 17. && self.pointer.is_none_or(|p| (y - p[1]).abs() > 17.) {
                p.label(plot.right() + 11., y, scale.format(tick), k.sub);
            }
        }
        let span = bars[bars.len() - 1].time.saturating_sub(bars[0].time);
        let (fmt, space) = if span >= 86400 * 120 {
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
            p.segment([x, all.y], [x, all.bottom()], 1., k.rule.alpha(0.43));
            if x + space * 0.45 < plot.right() {
                let width = space * 0.87;
                let left = (x - width / 2.).max(plot.x);
                if self
                    .cursor_label_x()
                    .is_some_and(|at| left < at + 56. && left + width > at - 56.)
                {
                    continue;
                }
                let label = caption(timestamp(b.time, fmt), k.sub);
                if left == plot.x {
                    p.labels.push(label.absolute(left, all.bottom() + 7.));
                } else {
                    p.labels.push(
                        row()
                            .absolute(left, all.bottom() + 7.)
                            .w(width)
                            .center()
                            .child(label),
                    );
                }
            }
        }
        p.segment(
            [plot.right(), all.y],
            [plot.right(), all.bottom()],
            1.,
            k.rule,
        );
        p.label(plot.right() + 11., all.bottom() + 14., "UTC", k.sub);
    }

    fn study(&self, p: &mut Layer, rect: Rect, s: Study) {
        let k = self.k;
        let values = &self.studies.values(s)[self.range.clone()];
        let color = k.study(s);
        let mut scale = Scale::new(rect, values.iter().flatten().copied().chain([0.]));
        p.horizontal(rect, rect.y, k.rule);
        if matches!(s, Study::Rsi | Study::Adx) {
            scale.min = 0.;
            scale.max = 100.;
        }
        if s == Study::Rsi {
            let band = Rect::new(rect.x, scale.y(70.), rect.w, scale.y(30.) - scale.y(70.));
            p.fill(band, 0., color.alpha(0.075));
            for y in [band.y, band.bottom()] {
                p.dashed([rect.x, y], [rect.right(), y], k.rule);
            }
        }
        let axis = self.axis;
        if matches!(s, Study::Volume | Study::Macd) {
            let slot = if s == Study::Macd { 2 } else { 0 };
            for (i, v) in values.iter().enumerate() {
                let n = v[slot];
                if n.is_finite() && n != 0. {
                    let x = axis.x(axis.start + i);
                    let half = (axis.step * 0.35).clamp(0.5, 16.);
                    let fill = if s == Study::Volume {
                        k.direction(&self.bars[axis.start + i])
                    } else if n > 0. {
                        k.up
                    } else {
                        k.down
                    };
                    p.fill(
                        Rect::between([x - half, scale.y(n)], [x + half, scale.y(0.)]),
                        0.6,
                        fill.alpha(0.58),
                    );
                }
            }
        }
        if s != Study::Volume {
            series(p, axis, scale, values, 0, color);
        }
        if s == Study::Macd {
            series(p, axis, scale, values, 1, k.gold);
        }
        let n = values[self.index - self.range.start][0];
        let label = if n.is_finite() {
            compact(n)
        } else {
            "…".into()
        };
        if rect.h > 16. {
            p.labels.push(
                row()
                    .absolute(rect.x, rect.y + 1.)
                    .h(17.)
                    .px(4.)
                    .fill(k.card.alpha(0.86))
                    .child(caption(s.title(), k.fg)),
            );
            p.label(rect.right() + 11., rect.center()[1], label, color);
        }
    }

    fn overview(&self, p: &mut Layer, r: Rect) {
        let k = self.k;
        p.fill(r, 4., k.raised);
        let scale = Scale::new(r, self.bars.iter().map(|b| b.close));
        let x = |i: usize| r.x + r.w * i as f32 / self.bars.len() as f32;
        let points = self
            .bars
            .iter()
            .enumerate()
            .map(|(i, b)| [x(i), scale.y(b.close)])
            .collect();
        p.stroke(points, 1., k.sub.alpha(0.76));
        let selection = Rect::new(
            x(self.range.start),
            r.y,
            x(self.range.end) - x(self.range.start),
            r.h,
        );
        p.fill(selection, 2., k.gold.alpha(0.12));
        p.border(selection, k.gold);
        for px in [selection.x, selection.right()] {
            p.fill(Rect::new(px - 1.5, r.center()[1] - 7., 3., 14.), 1., k.gold);
        }
        p.label(
            r.right() + 11.,
            r.center()[1],
            format!("{} bars", self.range.len()),
            k.sub,
        );
    }

    fn drawing(&self, p: &mut Layer, d: Drawing) {
        let k = self.k;
        let scale = self.geometry.scale;
        let axis = self.axis;
        let project = |anchor: Anchor| {
            let index = self
                .bars
                .binary_search_by_key(&anchor.time, |b| b.time)
                .ok()?;
            Some((index, [axis.x(index), scale.y(anchor.price)]))
        };
        let (Some((start, a)), Some((end, b))) = (project(d.a), project(d.b)) else {
            return;
        };
        let bounds = Rect::between(a, b);
        match d.tool {
            Tool::Cursor => return,
            Tool::Level => {
                p.horizontal(axis.rect, a[1], k.gold);
                p.label(
                    axis.rect.x + 4.,
                    a[1] - 10.,
                    scale.format(d.a.price),
                    k.gold,
                );
            }
            Tool::Trend => p.segment(a, b, 1.5, k.gold),
            Tool::Measure => {
                p.fill(bounds, 1., k.blue.alpha(0.14));
                p.border(bounds, k.blue);
                if d.a.price != 0. {
                    p.tag(
                        bounds.center(),
                        136.,
                        format!(
                            "{:+.2}% · {} bars",
                            100. * (d.b.price / d.a.price - 1.),
                            end.abs_diff(start)
                        ),
                        k.blue,
                        k.card,
                    );
                }
            }
            Tool::Fib => {
                for t in [0., 0.236, 0.382, 0.5, 0.618, 0.786, 1.] {
                    let n = d.b.price + (d.a.price - d.b.price) * t;
                    let y = scale.y(n);
                    p.horizontal(bounds, y, k.gold);
                    p.label(
                        bounds.x + 2.,
                        y - 10.,
                        format!("{:.1}%  {}", t * 100., scale.format(n)),
                        k.gold,
                    );
                }
            }
        }
        for pt in [a, b] {
            p.dot(pt, 3., k.gold);
        }
    }

    fn events(&self, p: &mut Layer, markers: &[Marker], replaying: bool) -> Option<El> {
        if !self.settings.events {
            return None;
        }
        let k = self.k;
        let mut hovered = Vec::new();
        for marker in markers {
            let Some(i) =
                marker_index(self.bars, marker.time, replaying).filter(|i| self.range.contains(i))
            else {
                continue;
            };
            let point = [self.axis.x(i), self.axis.rect.bottom() - 10.];
            let hot = self
                .pointer
                .is_some_and(|[x, y]| (x - point[0]).hypot(y - point[1]) < 10.);
            p.dot(point, if hot { 7. } else { 5. }, k.gold);
            p.dot(point, 2., k.card);
            if hot {
                hovered.push(marker);
            }
        }
        let [x, _] = self.pointer.filter(|_| !hovered.is_empty())?;
        let width = 300_f32.min(self.size[0] - 24.);
        let left = if x + width + 30. < self.size[0] {
            x + 15.
        } else {
            (x - width - 15.).max(12.)
        };
        let mut panel = k
            .panel()
            .absolute(left, 12.)
            .w(width)
            .padding(10.)
            .gap(4.)
            .max_h(self.size[1] - 24.)
            .fill(k.raised)
            .clip_rounded(8.);
        for event in hovered.iter().take(4) {
            panel = panel
                .child(k.body(&event.label).truncate())
                .child(caption(
                    timestamp(event.time, "%d %b %Y %H:%M:%S UTC"),
                    k.sub,
                ))
                .child(k.label(&event.detail).wrap());
        }
        if hovered.len() > 4 {
            panel = panel.child(k.label(format!("{} more events here", hovered.len() - 4)));
        }
        Some(panel)
    }
}

impl Plot {
    fn active(self) -> impl Iterator<Item = Study> {
        STUDIES
            .into_iter()
            .filter(move |s| self.enabled[*s as usize])
    }
}

fn paint_prices(p: &mut Layer, axis: Axis, scale: Scale, bars: &[Bar], style: Style, k: Ink) {
    let half = (axis.step * 0.34).clamp(0.5, 16.);
    if matches!(style, Style::Line | Style::Area) {
        let points: Vec<_> = bars
            .iter()
            .enumerate()
            .map(|(i, b)| [axis.x(axis.start + i), scale.y(b.close)])
            .collect();
        let end = points[points.len() - 1];
        if style == Style::Area && points.len() > 1 {
            let mut fill = points.clone();
            fill.push([end[0], scale.rect.bottom()]);
            fill.push([points[0][0], scale.rect.bottom()]);
            p.shape = std::mem::take(&mut p.shape).fill_gradient(
                fill,
                ShapeGradient::vertical(k.up.alpha(0.32), k.up.alpha(0.015)),
            );
        }
        p.dot(end, 3., k.up);
        p.stroke(points, 1.8, k.up);
        return;
    }
    for (i, bar) in bars.iter().enumerate() {
        let x = axis.x(axis.start + i);
        let color = k.direction(bar);
        let open = scale.y(bar.open);
        let close = scale.y(bar.close);
        p.segment([x, scale.y(bar.high)], [x, scale.y(bar.low)], 1.15, color);
        if style == Style::Ohlc {
            p.segment([x - half, open], [x, open], 1.6, color);
            p.segment([x, close], [x + half, close], 1.6, color);
        } else {
            let h = (close - open).abs().max(1.2);
            p.fill(
                Rect::new(x - half, (open + close - h) / 2., 2. * half, h),
                0.7,
                color,
            );
        }
    }
}

fn series(p: &mut Layer, axis: Axis, scale: Scale, values: &[[f64; 3]], slot: usize, color: Color) {
    let mut points = Vec::with_capacity(values.len());
    for (i, v) in values.iter().enumerate() {
        if v[slot].is_finite() {
            points.push([axis.x(axis.start + i), scale.y(v[slot])]);
        } else if !points.is_empty() {
            p.stroke(std::mem::take(&mut points), 1.45, color);
        }
    }
    p.stroke(points, 1.45, color);
}
