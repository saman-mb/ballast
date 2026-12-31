//! Coordinate conversion and gestures share the exact geometry drawn by each pane.
use super::paint::Geometry;
use super::*;
use rune::{Cursor, Key, Phase};

impl Desk {
    fn inspect_bar(&mut self, g: Geometry, pos: [f32; 2]) {
        let bars = self.charts.visible(&self.bars);
        let time = g
            .index(pos, self.charts.view, bars.len())
            .map(|i| bars[i].time);
        self.charts.crosshair[g.pane] = time;
        self.charts.pointer[g.pane] = Some(pos);
    }

    fn navigate(&mut self, g: Geometry, at: [f32; 2], factor: f32, dx: f32) -> bool {
        if !g.all.contains(at) {
            return false;
        }
        let len = self.charts.visible(&self.bars).len();
        if len == 0 {
            return false;
        }
        let view = &mut self.charts.view;
        if factor != 1. {
            view.zoom(len, factor, (at[0] - g.all.x) / g.all.w);
        }
        view.offset += dx * view.count.min(len) as f32 / g.all.w;
        view.range(len);
        self.inspect_bar(g, at);
        self.save_chart_layout();
        true
    }

    fn chart_press(&mut self, g: Geometry, pos: [f32; 2], clicks: u32) {
        if self.charts.tool == Tool::Cursor {
            if clicks == 2 && g.all.contains(pos) {
                self.charts.view = View::default();
                self.save_chart_layout();
            }
            return;
        }
        let Some(a) = g.anchor(pos, self.charts.view, self.charts.visible(&self.bars)) else {
            return;
        };
        if self.charts.tool == Tool::Level || self.charts.anchor.is_some() {
            self.charts.drawings.push(Drawing {
                tool: self.charts.tool,
                a: self.charts.anchor.take().unwrap_or(a),
                b: a,
            });
            self.charts.tool = Tool::Cursor;
        } else {
            self.charts.anchor = Some(a);
        }
    }
}

impl Geometry {
    pub(super) fn input(self, el: El, k: Ink, pointer: Option<[f32; 2]>) -> El {
        let cursor = match pointer {
            Some(p) if self.nav.is_some_and(|nav| nav.contains(p)) => Cursor::Grab,
            Some(p) if self.all.contains(p) => Cursor::Crosshair,
            _ => Cursor::Default,
        };
        el.hit()
            .cursor(cursor)
            .focusable(true)
            .focus_ring(2., 1., k.blue)
            .on_hover_change(move |s: &mut Desk, inside, _| {
                if !inside {
                    s.charts.pointer[self.pane] = None;
                    s.charts.crosshair[self.pane] = None;
                }
            })
            .on_pointer_move_local(move |s: &mut Desk, e, tx| {
                s.inspect_bar(self, [e.x, e.y]);
                tx.instant();
            })
            .on_wheel(move |s: &mut Desk, e, tx| {
                tx.instant();
                s.navigate(self, [e.x, e.y], (-e.dy * 0.006).exp(), e.dx)
            })
            .on_magnify(move |s: &mut Desk, e, tx| {
                tx.instant();
                s.navigate(self, [e.x, e.y], 1. / (1. + e.delta).max(0.01), 0.)
            })
            .on_smart_magnify(move |s: &mut Desk, x, y, _| {
                if !self.all.contains([x, y]) {
                    return false;
                }
                s.charts.view = View::default();
                s.save_chart_layout();
                true
            })
            .on_drag(move |s: &mut Desk, d, tx| {
                tx.instant();
                let pos = [d.x, d.y];
                let start = [d.start_x, d.start_y];
                let len = s.charts.visible(&s.bars).len();
                if len == 0 {
                    return;
                }
                let view = &mut s.charts.view;
                if d.phase == Phase::Down {
                    view.range(len);
                    d.data = view.offset;
                }
                if d.cancelled() {
                    view.offset = d.data;
                    return;
                }
                if let Some(nav) = self.nav.filter(|nav| nav.contains(start)) {
                    let center = (nav.right() - d.x) / nav.w * len as f32;
                    view.offset = center - view.count.min(len) as f32 / 2.;
                    view.range(len);
                } else if self.all.contains(start) {
                    if d.dx.hypot(d.dy) <= 4. {
                        if d.phase == Phase::Up {
                            s.chart_press(self, pos, d.clicks);
                        }
                    } else {
                        view.offset = d.data + d.dx * view.count.min(len) as f32 / self.all.w;
                        view.range(len);
                    }
                }
                s.inspect_bar(self, pos);
            })
            .on_key(move |s: &mut Desk, ev, _| {
                let len = s.charts.visible(&s.bars).len();
                let view = &mut s.charts.view;
                match ev.key {
                    Key::Left => view.offset += 1.,
                    Key::Right => view.offset -= 1.,
                    Key::Up => view.zoom(len, 0.75, 0.5),
                    Key::Down => view.zoom(len, 1.35, 0.5),
                    Key::Home => view.offset = len as f32,
                    Key::End => view.offset = 0.,
                    _ => return false,
                }
                view.range(len);
                s.save_chart_layout();
                true
            })
    }
}
