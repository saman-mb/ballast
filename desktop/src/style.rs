//! Shared visual vocabulary. Theme follows the window unless overridden in Settings.
use crate::Desk;
use rune::{col, el, icon, row, text, text_input, Color, Cursor, El, Icon, TextEdit, TextStyle};
use rust_decimal::Decimal;

#[derive(Clone, Copy)]
pub struct Ink {
    pub dark: bool,
    pub bg: Color,
    pub card: Color,
    pub raised: Color,
    pub rule: Color,
    pub fg: Color,
    pub sub: Color,
    pub up: Color,
    pub down: Color,
    pub gold: Color,
    pub blue: Color,
}

pub fn font(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).tracking(if size >= 24. { -0.7 } else { -0.12 })
}

pub fn figure(value: impl Into<String>, size: f32, color: Color) -> El {
    text(value.into())
        .font(font(size, 600.).features("tnum"))
        .color(color)
}

pub fn space() -> El {
    el().grow(1.)
}

pub fn line() -> El {
    row().items_center().gap(10.)
}

pub fn flow() -> El {
    line().flex_wrap().gap(6.)
}

impl Ink {
    pub fn new(dark: bool) -> Self {
        let c = |night, day| Color::srgb(if dark { night } else { day });
        Self {
            dark,
            bg: c(0x0b131e, 0xf3f6f9),
            card: c(0x111f2e, 0xffffff),
            raised: c(0x1b2d40, 0xe7edf3),
            rule: c(0x26394c, 0xd9e1e9),
            fg: c(0xf1f5fa, 0x142637),
            sub: c(0x9db1c5, 0x53697e),
            up: c(0x55dcba, 0x00785e),
            down: c(0xff8d91, 0xb53843),
            gold: c(0xf1c47c, 0x925d0a),
            blue: c(0x8ab8ff, 0x2e62b1),
        }
    }
    pub fn sign(self, value: Option<Decimal>) -> Color {
        match value {
            Some(v) if v < Decimal::ZERO => self.down,
            Some(v) if v > Decimal::ZERO => self.up,
            _ => self.sub,
        }
    }
    pub fn label(self, value: impl Into<String>) -> El {
        text(value.into()).font(font(13., 400.)).color(self.sub)
    }
    pub fn body(self, value: impl Into<String>) -> El {
        text(value.into()).font(font(14., 400.)).color(self.fg)
    }
    pub fn heading(self, value: impl Into<String>) -> El {
        text(value.into()).font(font(17., 620.)).color(self.fg)
    }
    pub fn panel(self) -> El {
        col()
            .radius(12.)
            .fill(self.card)
            .border(1., self.rule)
            .padding(18.)
            .gap(14.)
    }
    pub fn divider(self) -> El {
        el().h(1.).fill(self.rule)
    }
    pub fn dot(self, color: Color) -> El {
        el().size(7., 7.).radius(4.).fill(color)
    }
    pub fn tag(self, value: impl Into<String>, color: Color) -> El {
        row()
            .center()
            .h(24.)
            .px(9.)
            .radius(6.)
            .fill(color.alpha(0.11))
            .child(text(value.into()).font(font(12., 580.)).color(color))
    }
    pub fn press(self, key: impl Into<String>, label: impl Into<String>) -> El {
        row()
            .key(key.into())
            .role("button")
            .label(label.into())
            .focusable(true)
            .focus_ring(2., 2., self.blue)
            .cursor(Cursor::Pointer)
            .items_center()
            .hover_fill(self.fg.alpha(0.07))
            .press_fill(self.fg.alpha(0.13))
    }
    pub fn button(self, key: impl Into<String>, label: impl Into<String>, selected: bool) -> El {
        let label = label.into();
        let fg = if selected { self.gold } else { self.fg };
        self.press(key, label.clone())
            .px(10.)
            .h(28.)
            .center()
            .gap(6.)
            .radius(7.)
            .fill(if selected {
                self.gold.alpha(0.14)
            } else {
                self.raised
            })
            .hover_fill(if selected {
                self.gold.alpha(0.21)
            } else {
                self.rule
            })
            .child(text(label).font(font(13., 550.)).color(fg).truncate())
    }
    pub fn action(self, key: impl Into<String>, label: impl Into<String>) -> El {
        let label = label.into();
        let fill = if self.dark { self.gold } else { self.fg };
        let fg = if self.dark { self.bg } else { self.card };
        self.press(key, label.clone())
            .px(15.)
            .h(36.)
            .center()
            .radius(8.)
            .fill(fill)
            .hover_fill(fill.alpha(0.86))
            .press_fill(fill.alpha(0.73))
            .child(text(label).font(font(14., 620.)).color(fg).truncate())
    }
    pub fn link(self, key: impl Into<String>, label: impl Into<String>) -> El {
        let label = label.into();
        self.press(key, label.clone())
            .h(30.)
            .px(5.)
            .gap(4.)
            .radius(6.)
            .child(
                self.label(label)
                    .font(font(13., 600.))
                    .color(self.gold)
                    .truncate(),
            )
            .child(self.icon("right", 14., self.gold))
    }
    pub fn field(self, key: impl Into<String>, hint: &str, edit: &TextEdit) -> El {
        text_input(edit, font(14., 400.))
            .key(key.into())
            .single_line()
            .label(hint.to_string())
            .color(self.fg)
            .placeholder(hint.to_string(), self.sub)
            .fill(self.bg)
            .border(1., self.rule)
            .focus_ring(2., 1., self.gold)
            .radius(7.)
            .h(36.)
            .px(11.)
            .min_w(0.)
    }
    pub fn toggle(self, key: &str, label: &str, on: bool) -> El {
        self.press(key, label)
            .role("switch")
            .checked(on)
            .gap(11.)
            .py(7.)
            .radius(6.)
            .child(
                el().size(32., 19.)
                    .radius(10.)
                    .fill(if on { self.up } else { self.sub.alpha(0.4) })
                    .child(
                        el().key(format!("{key}-thumb"))
                            .size(13., 13.)
                            .radius(7.)
                            .fill(if on { self.bg } else { self.card })
                            .absolute(if on { 16. } else { 3. }, 3.)
                            .motion(rune::tok::motion::SNAPPY),
                    ),
            )
            .child(self.body(label).wrap().shrink())
    }
    pub fn metric(self, name: &str, value: impl Into<String>, color: Color) -> El {
        col()
            .gap(6.)
            .min_w(0.)
            .grow(1.)
            .child(self.label(name).truncate())
            .child(figure(value, 21., color).truncate())
    }
    pub fn pair(self, label: &str, value: impl Into<String>) -> El {
        line()
            .child(self.label(label).grow(1.))
            .child(self.body(value).truncate())
    }
    pub fn empty(self, title: &str, message: &str) -> El {
        col()
            .py(18.)
            .gap(6.)
            .child(self.body(title).font(font(15., 580.)))
            .child(self.label(message).wrap())
    }
    pub fn icon(self, name: &str, size: f32, color: Color) -> El {
        icon(glyph(name), size).color(color).a11y_hidden()
    }
}

impl Desk {
    pub fn ink(&self, cx: &rune::Cx<Self>) -> Ink {
        Ink::new(match self.prefs.theme.as_str() {
            "Light" => false,
            "Dark" => true,
            _ => cx.system_dark(),
        })
    }
}

// Hand-drawn strokes on one 24 pt grid. The filled mark mirrors the packaged app icon.
fn glyph(name: &str) -> &'static Icon {
    macro_rules! stroke {
        ($name:literal, $path:literal) => {
            &Icon {
                name: concat!("ballast-", $name), view: 24.,
                body: concat!(r#"<path fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round" stroke-linecap="round" d=""#, $path, r#""/>"#),
            }
        };
    }
    match name {
        "keel" => &Icon { name: "ballast-keel", view: 24., body: r#"<path fill="currentColor" d="M1 15h22l-3.8 4H4.8zM11 1L3.5 13H11zM13 5v8h7zM7 21h10v1.5H7z"/>"# },
        "portfolio" => stroke!("portfolio", "M10 3a9 9 0 1 0 11 11H10zM14 2a9 9 0 0 1 8 8h-8z"),
        "chart" => stroke!("chart", "M5 5v4m0 8v3M3 9h4v8H3zM12 2v3m0 8v5M10 5h4v8h-4zM19 8v3m0 7v4M17 11h4v7h-4z"),
        "strategy" => stroke!("strategy", "M3 6h12m4 0h2M3 12h3m4 0h11M3 18h9m4 0h5M15 4v4h4V4zM6 10v4h4v-4zM12 16v4h4v-4z"),
        "activity" => stroke!("activity", "M2 12h5l3-9 4 18 3-9h5"),
        "analytics" => stroke!("analytics", "M3 20h18M5 16v-6m7 6V4m7 12V8"),
        "analyst" => stroke!("analyst", "M20 14v2a2 2 0 0 1-2 2H9l-5 3v-3a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2h7M17 2l1.6 4.4L23 8l-4.4 1.6L17 14l-1.6-4.4L11 8l4.4-1.6zM6 11h4"),
        "research" => stroke!("research", "M8 3h8M10 3v6l-6 10q-1 2 2 2h12q3 0 2-2L14 9V3M8 14h8"),
        "shield" => stroke!("shield", "M12 2l8 3v6q0 7-8 11-8-4-8-11V5zM8.5 12l2.5 2.5 5-5"),
        "settings" => stroke!("settings", "M10 2h4l.7 2.6 2 .9 2.5-1.2 2.1 3.6-2 1.9v4.4l2 1.9-2.1 3.6-2.5-1.2-2 .9L14 22h-4l-.7-2.6-2-.9-2.5 1.2-2.1-3.6 2-1.9V9.8l-2-1.9 2.1-3.6 2.5 1.2 2-.9zM15.5 12a3.5 3.5 0 1 1-7 0 3.5 3.5 0 0 1 7 0"),
        "search" => stroke!("search", "M17 10a7 7 0 1 1-14 0 7 7 0 0 1 14 0M15 15l6 6"),
        "left" => stroke!("left", "M15 5l-7 7 7 7"),
        "right" => stroke!("right", "M9 5l7 7-7 7"),
        "up" => stroke!("up", "M5 18L18 5M7 5h11v11"),
        "down" => stroke!("down", "M5 5l13 13M7 18h11V7"),
        "time" => stroke!("time", "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0M12 6v6l4 2"),
        "camera" => stroke!("camera", "M2 7h5l2-3h6l2 3h5v13H2zM16 13a4 4 0 1 1-8 0 4 4 0 0 1 8 0"),
        "compare" => stroke!("compare", "M3 8h17l-4-4M21 16H4l4 4"),
        "draw" => stroke!("draw", "M4 16L17 3l4 4L8 20l-5 1zM14 6l4 4"),
        "indicator" => stroke!("indicator", "M2 17L8 9l4 4 9-10M2 21h20"),
        "bell" => stroke!("bell", "M5 10a7 7 0 1 1 14 0q0 5 2 7H3q2-2 2-7M10 20q2 3 4 0"),
        "replay" => stroke!("replay", "M3 4v6h6M3 10a9 9 0 1 1 1 7M11 8l5 4-5 4z"),
        "check" => stroke!("check", "M4 12l5 5L20 6"),
        "close" => stroke!("close", "M5 5l14 14M5 19L19 5"),
        "feed" => stroke!("feed", "M4 20v-3m5 3v-7m5 7V9m5 11V4"),
        "send" => stroke!("send", "M12 20V4m-7 7 7-7 7 7"),
        _ => stroke!("more", "M4 12h1m6 0h1m6 0h1"),
    }
}
