use crate::Page;
use egui::{epaint::PathShape, Color32 as C, *};
pub fn fonts(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    let mut install = |name: &str, bytes: &'static [u8], family: FontFamily| {
        fonts
            .font_data
            .insert(name.into(), FontData::from_static(bytes).into());
        let mut order = fonts.families[&FontFamily::Proportional].clone();
        order.insert(0, name.into());
        fonts.families.insert(family, order);
    };
    install(
        "Inter",
        include_bytes!("../assets/Inter-440.ttf"),
        FontFamily::Proportional,
    );
    install(
        "Display",
        include_bytes!("../assets/Inter-630.ttf"),
        FontFamily::Name("Display".into()),
    );
    install(
        "Plex",
        include_bytes!("../assets/IBMPlexMono.ttf"),
        FontFamily::Monospace,
    );
    ctx.set_fonts(fonts);
}
pub fn title(n: f32) -> FontId {
    FontId::new(n, FontFamily::Name("Display".into()))
}
#[derive(Clone, Copy)]
pub struct Ink {
    pub bg: C,
    pub card: C,
    pub rule: C,
    pub fg: C,
    pub sub: C,
    pub up: C,
    pub down: C,
    pub gold: C,
}
impl Ink {
    pub fn new(dark: bool) -> Self {
        let color = |n: u32| C::from_rgb((n >> 16) as u8, (n >> 8) as u8, n as u8);
        let [bg, card, rule, fg, sub, up, down, gold] = if dark {
            [
                0x0c141c, 0x121f2a, 0x253746, 0xe9eef2, 0x99b1c2, 0x55c3a7, 0xf28a7b, 0xd9b97d,
            ]
        } else {
            [
                0xf1f5f7, 0xffffff, 0xd8e1e7, 0x132736, 0x486377, 0x087057, 0xbb3931, 0x885a0d,
            ]
        };
        Self {
            bg: color(bg),
            card: color(card),
            rule: color(rule),
            fg: color(fg),
            sub: color(sub),
            up: color(up),
            down: color(down),
            gold: color(gold),
        }
    }
    pub fn apply(self, ctx: &Context, dark: bool) {
        ctx.style_mut(|style| {
            let v = &mut style.visuals;
            *v = if dark {
                Visuals::dark()
            } else {
                Visuals::light()
            };
            v.panel_fill = self.bg;
            v.window_fill = self.card;
            v.extreme_bg_color = self.bg;
            v.faint_bg_color = self.card;
            v.override_text_color = Some(self.fg);
            v.hyperlink_color = self.gold;
            v.selection.bg_fill = self.up.gamma_multiply(0.35);
            v.selection.stroke = Stroke::new(1.0_f32, self.up);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, self.rule);
            v.widgets.inactive.weak_bg_fill = self.rule;
            v.widgets.hovered.weak_bg_fill = self.gold.gamma_multiply(0.22);
            v.widgets.active.weak_bg_fill = self.gold.gamma_multiply(0.4);
            v.widgets.open.weak_bg_fill = self.rule;
            style.spacing.item_spacing = vec2(10., 8.);
            style.spacing.button_padding = vec2(12., 7.);
            style.spacing.interact_size.y = 28.;
            style.spacing.window_margin = Margin::same(20);
            style
                .text_styles
                .insert(TextStyle::Body, FontId::proportional(14.));
            style
                .text_styles
                .insert(TextStyle::Button, FontId::proportional(14.));
            style.text_styles.insert(TextStyle::Heading, title(24.));
            style
                .text_styles
                .insert(TextStyle::Monospace, FontId::monospace(13.));
        });
    }
    pub fn text(self, ui: &mut Ui, msg: impl Into<String>) {
        ui.label(RichText::new(msg).color(self.sub).size(13.));
    }
    pub fn heading(self, ui: &mut Ui, msg: impl Into<String>) {
        ui.label(RichText::new(msg).color(self.fg).font(title(17.)));
    }
    pub fn paper(self) -> Frame {
        Frame::new()
            .inner_margin(20)
            .fill(self.card)
            .corner_radius(12)
    }
    pub fn value(self, ui: &mut Ui, key: &str, value: impl Into<String>, c: C) {
        ui.vertical(|ui| {
            self.text(ui, key);
            ui.label(RichText::new(value).color(c).font(title(20.)));
        });
    }
    pub fn tag(self, ui: &mut Ui, text: impl Into<String>, c: C) -> Response {
        ui.add(
            Button::new(RichText::new(text).size(13.).color(c))
                .corner_radius(7.)
                .fill(c.gamma_multiply(0.11))
                .stroke(Stroke::NONE),
        )
    }
    pub fn action(self, ui: &mut Ui, msg: &str) -> bool {
        ui.add(
            Button::new(
                RichText::new(msg)
                    .font(title(14.))
                    .color(C::from_rgb(10, 24, 30)),
            )
            .fill(C::from_rgb(218, 188, 135))
            .corner_radius(6.),
        )
        .clicked()
    }
    pub fn line(self, ui: &mut Ui) {
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.), Sense::hover());
        ui.painter()
            .hline(r.x_range(), r.top(), Stroke::new(1.0_f32, self.rule));
    }
}

pub fn mark(p: &Painter, center: Pos2, r: f32, c: C) {
    let pt = |x: f32, y: f32| center + vec2(x * r, y * r);
    let hull = |pts: &[(f32, f32)], color: C| {
        p.add(PathShape::convex_polygon(
            pts.iter().map(|(x, y)| pt(*x, *y)).collect(),
            color,
            Stroke::NONE,
        ))
    };
    hull(&[(-0.96, 0.22), (0.94, 0.22), (0.54, 0.7), (-0.55, 0.7)], c);
    hull(&[(-0.78, 0.05), (-0.08, -0.98), (-0.08, 0.05)], c);
    hull(
        &[(0.08, 0.05), (0.08, -0.64), (0.71, 0.05)],
        c.gamma_multiply(0.68),
    );
    p.line_segment([pt(-0.38, 0.93), pt(0.38, 0.93)], Stroke::new(1.7_f32, c));
}
pub fn nav(ui: &mut Ui, page: Page, selected: bool, k: Ink, wide: bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 39.), Sense::click());
    let p = ui.painter();
    let c = if selected {
        k.gold
    } else if resp.hovered() {
        k.fg
    } else {
        k.sub
    };
    if selected || resp.hovered() {
        p.rect_filled(
            r,
            7.,
            if selected {
                k.gold.gamma_multiply(0.105)
            } else {
                k.rule.gamma_multiply(0.6)
            },
        );
    }
    let org = r.left_center() + vec2(21., 0.);
    let pt = |x: i32, y: i32| org + vec2(x as f32, y as f32);
    let st = Stroke::new(1.55_f32, c);
    let line = |path: &[(i32, i32)]| {
        p.add(Shape::line(
            path.iter().map(|&(x, y)| pt(x, y)).collect(),
            st,
        ));
    };
    let rect = |x, y, a, b| {
        p.rect_stroke(
            Rect::from_two_pos(pt(x, y), pt(a, b)),
            1.,
            st,
            StrokeKind::Middle,
        );
    };
    match page {
        Page::Overview => {
            p.circle_stroke(org, 8., st);
            line(&[(0, -8), (0, 0), (8, 0)])
        }
        Page::Markets => {
            line(&[(-8, 7), (-8, -7)]);
            rect(-6, -3, -3, 3);
            rect(2, -6, 6, 0);
            line(&[(4, 0), (4, 6)]);
            line(&[(-4, -7), (-4, -3)])
        }
        Page::Strategies => {
            for (y, x) in [(-5, -3), (1, 4), (7, 0)] {
                line(&[(-8, y), (x - 2, y)]);
                line(&[(x + 2, y), (8, y)]);
                p.circle_stroke(pt(x, y), 2., st);
            }
        }
        Page::Analyst => {
            line(&[
                (-8, -7),
                (8, -7),
                (8, 5),
                (-2, 5),
                (-7, 9),
                (-7, 5),
                (-8, 5),
                (-8, -7),
            ]);
            line(&[(-4, -2), (4, -2)]);
            line(&[(-4, 1), (0, 1)])
        }
        Page::Activity => line(&[(-9, 0), (-5, 0), (-2, -7), (2, 7), (5, 0), (9, 0)]),
        Page::Analytics => {
            for (x, y) in [(-6, 1), (-1, -3), (4, -8)] {
                rect(x, y, x + 2, 7)
            }
        }
        Page::Research => {
            line(&[(-4, -8), (4, -8)]);
            line(&[(-2, -8), (-2, -2), (-8, 7), (8, 7), (2, -2), (2, -8)]);
            line(&[(-5, 2), (5, 2)])
        }
        Page::Risk => {
            line(&[
                (-7, -5),
                (0, -8),
                (7, -5),
                (7, 2),
                (0, 9),
                (-7, 2),
                (-7, -5),
            ]);
            line(&[(-3, 0), (-1, 2), (3, -2)])
        }
        Page::Settings => {
            p.circle_stroke(org, 6., st);
            p.circle_stroke(org, 2., st);
            for i in 0..8 {
                let d = Vec2::angled(i as f32 * std::f32::consts::FRAC_PI_4);
                p.line_segment([org + d * 6., org + d * 9.], st);
            }
        }
    }
    if wide {
        p.text(
            r.left_center() + vec2(42., 0.),
            Align2::LEFT_CENTER,
            page.label(),
            if selected {
                title(14.)
            } else {
                FontId::proportional(14.)
            },
            c,
        );
    }
    resp.widget_info(|| {
        WidgetInfo::selected(WidgetType::SelectableLabel, true, selected, page.label())
    });
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(page.label())
        .clicked()
}
