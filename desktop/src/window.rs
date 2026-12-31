//! Native window restoration and a read-only migration of the previous desktop layout.
use crate::{worker::Prefs, Desk};
use rune::{Tx, WindowPlacement};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    position: Option<(i32, i32)>,
    size: (u32, u32),
    scale: f64,
    maximized: bool,
}

impl Placement {
    pub fn points(&self) -> (f32, f32) {
        let scale = self.scale.max(0.1) as f32;
        (
            (self.size.0 as f32 / scale).clamp(780., 7680.),
            (self.size.1 as f32 / scale).clamp(560., 4320.),
        )
    }

    pub fn native(&self) -> Option<WindowPlacement> {
        Some(WindowPlacement {
            position: self.position?,
            content_size: self.size,
            scale: self.scale,
            maximized: self.maximized,
            ..Default::default()
        })
    }
}

impl Desk {
    pub fn placement(&mut self, p: WindowPlacement, _: &mut Tx) -> bool {
        if p.minimized || p.full_screen || !p.scale.is_finite() || p.scale <= 0. {
            return false;
        }
        let placement = if p.maximized {
            self.prefs.window.map(|w| Placement {
                maximized: true,
                ..w
            })
        } else {
            (p.content_size.0 > 0 && p.content_size.1 > 0).then_some(Placement {
                position: Some(p.position),
                size: p.content_size,
                scale: p.scale,
                maximized: false,
            })
        };
        if placement.is_some() && self.prefs.window != placement {
            self.prefs.window = placement;
            self.save();
        }
        false
    }
}

// eframe saved a map of RON strings. Egui's persisted entries carry build-specific
// type IDs, so match the complete typed Layout rather than relying on a hash.
// Other UI memory, including old input state, is deliberately discarded.
#[derive(Deserialize)]
struct Memory {
    data: Entries,
}
#[derive(Deserialize)]
struct Entries(Vec<(u64, Entry)>);
#[derive(Deserialize)]
struct Entry {
    ron: String,
}
#[derive(Deserialize)]
struct Window {
    inner_size_points: Option<Size>,
}
#[derive(Deserialize)]
struct Size {
    x: f32,
    y: f32,
}

pub fn import(root: &Path, prefs: &mut Prefs) {
    let path = root.join("layout.ron");
    if !path
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 4 * 1024 * 1024)
    {
        return;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let Ok(map) = ron::from_str::<BTreeMap<String, String>>(&text) else {
        return;
    };
    if let Some(memory) = map
        .get("egui")
        .and_then(|s| ron::from_str::<Memory>(s).ok())
    {
        if let Some(layout) = memory
            .data
            .0
            .iter()
            .find_map(|(_, entry)| ron::from_str(&entry.ron).ok())
        {
            prefs.chart_layout = layout;
        }
    }
    if let Some(size) = map
        .get("window")
        .and_then(|s| ron::from_str::<Window>(s).ok())
        .and_then(|window| window.inner_size_points)
    {
        if size.x.is_finite() && size.y.is_finite() && size.x > 0. && size.y > 0. {
            prefs.window = Some(Placement {
                size: (size.x.round() as u32, size.y.round() as u32),
                scale: 1.,
                ..Default::default()
            });
        }
    }
}
