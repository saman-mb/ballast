//! The system menu sends intents to the desktop. It never talks to the engine.
#[cfg(target_os = "linux")]
mod linux;
mod login;

#[cfg(target_os = "linux")]
pub use linux::configure;
pub use login::autostart;

use std::sync::mpsc;
use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIcon, TrayIconBuilder,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Ask,
    Activity,
    Halt,
    Settings,
    Quit,
    Privacy,
}

pub struct Resident {
    events: mpsc::Receiver<Action>,
    #[cfg(not(target_os = "linux"))]
    menu: NativeMenu,
    #[cfg(target_os = "linux")]
    menu: linux::GtkMenu,
    last: (String, String),
}

impl Resident {
    pub fn new(ctx: egui::Context) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        let menu = linux::GtkMenu::new()?;
        #[cfg(not(target_os = "linux"))]
        let menu = NativeMenu::new()?;

        let (sender, events) = mpsc::channel();
        // The native event loop still runs when the root viewport is hidden.
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            dispatch(&ctx, &sender, &event.id.0);
        }));
        Ok(Self {
            events,
            menu,
            last: Default::default(),
        })
    }

    pub fn poll(&mut self) -> Option<Action> {
        self.events.try_recv().ok()
    }

    /// The caller supplies privacy-filtered text, optionally with a sparkline on line two.
    pub fn update(&mut self, summary: &str, health: &str) {
        if self.last.0 != summary || self.last.1 != health {
            self.menu.update(summary, health);
            summary.clone_into(&mut self.last.0);
            health.clone_into(&mut self.last.1);
        }
    }

    pub fn set_private(&self, private: bool) {
        self.menu.set_private(private);
    }
}

fn dispatch(ctx: &egui::Context, sender: &mpsc::Sender<Action>, id: &str) {
    let action = match id {
        "open" => Action::Open,
        "ask" => Action::Ask,
        "activity" => Action::Activity,
        "halt" => Action::Halt,
        "settings" => Action::Settings,
        "quit" => Action::Quit,
        "privacy" => Action::Privacy,
        _ => return,
    };
    if sender.send(action).is_ok() {
        if !matches!(action, Action::Privacy | Action::Quit) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        ctx.request_repaint();
    }
}

struct NativeMenu {
    tray: TrayIcon,
    summary: MenuItem,
    status: MenuItem,
    privacy: CheckMenuItem,
}

impl NativeMenu {
    fn new() -> Result<Self, String> {
        let summary = MenuItem::new("Ballast", false, None);
        let status = MenuItem::new("Paper · Connecting…", false, None);
        let privacy = CheckMenuItem::with_id("privacy", "Privacy mode", true, false, None);
        let action = |id: &str, label: &str| MenuItem::with_id(id, label, true, None);
        let menu = Menu::with_items(&[
            &summary,
            &status,
            &PredefinedMenuItem::separator(),
            &action("open", "Open Ballast"),
            &action("ask", "Ask Ballast…"),
            &action("activity", "Activity"),
            &PredefinedMenuItem::separator(),
            &action("halt", "Halt trading…"),
            &privacy,
            &action("settings", "Settings…"),
            &PredefinedMenuItem::separator(),
            &action("quit", "Quit Ballast Desktop"),
        ])
        .map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        let icon = decode(include_bytes!("../../ops/desktop/tray.png"))?;
        #[cfg(not(target_os = "macos"))]
        let icon = decode(include_bytes!("../../ops/desktop/tray-color.png"))?;
        let icon =
            Icon::from_rgba(icon.rgba, icon.width, icon.height).map_err(|e| e.to_string())?;
        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_icon_as_template(true)
            .with_menu_on_left_click(true)
            .with_tooltip("Ballast · Paper")
            .with_menu(Box::new(menu))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tray,
            summary,
            status,
            privacy,
        })
    }

    fn set_private(&self, private: bool) {
        if self.privacy.is_checked() != private {
            self.privacy.set_checked(private);
        }
    }

    fn update(&self, summary: &str, health: &str) {
        let compact = summary.lines().next().unwrap_or_default();
        self.tray.set_title(Some(compact));
        let _ = self
            .tray
            .set_tooltip(Some(format!("Ballast · {compact}\n{health}")));
        self.summary
            .set_text(summary.replace('\n', "   ").replace('&', "&&"));
        self.status.set_text(health.replace('&', "&&"));
    }
}

/// Preserve the exact formatted value in the menu bar. The trend line is
/// graphical only and samples at most sixteen marks including both ends.
pub fn with_chart(mut value: String, points: &[(i64, rust_decimal::Decimal)]) -> String {
    use rust_decimal::prelude::ToPrimitive;
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let count = points.len().min(16);
    if count < 2 {
        return value;
    }
    let samples = (0..count).filter_map(|i| {
        let index = i * (points.len() - 1) / (count - 1);
        points[index].1.to_f64()
    });
    let low = samples.clone().fold(f64::INFINITY, f64::min);
    let high = samples.clone().fold(f64::NEG_INFINITY, f64::max);
    value.push('\n');
    for y in samples {
        let level = if high > low {
            ((y - low) / (high - low) * 7.0).round() as usize
        } else {
            3
        };
        value.push(BARS[level]);
    }
    value
}

fn decode(bytes: &[u8]) -> Result<egui::IconData, String> {
    let mut reader = png::Decoder::new(bytes)
        .read_info()
        .map_err(|e| e.to_string())?;
    let mut rgba = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut rgba).map_err(|e| e.to_string())?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return Err("Ballast icons require 8-bit RGBA".into());
    }
    Ok(egui::IconData {
        rgba,
        width: info.width,
        height: info.height,
    })
}

pub fn icon() -> Result<egui::IconData, String> {
    decode(include_bytes!("../../ops/desktop/ballast.png"))
}

/// Called on a worker. Notification permission is optional.
pub fn notify(title: &str, message: &str) {
    #[cfg(target_os = "macos")]
    {
        // Never send a notification under the library's fallback Finder identity.
        static REGISTERED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !REGISTERED.get_or_init(|| notify_rust::set_application("dev.ballast.desktop").is_ok()) {
            return;
        }
    }
    let mut notification = notify_rust::Notification::new();
    #[cfg(target_os = "windows")]
    notification.app_id("dev.ballast.desktop");
    let _ = notification
        .appname("Ballast")
        .summary(title)
        .body(message)
        .show();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_menu_wakes_the_root_viewport_for_interactive_actions_only() {
        use egui::{ViewportCommand, ViewportId};
        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        for (id, action) in [
            ("open", Action::Open),
            ("ask", Action::Ask),
            ("activity", Action::Activity),
            ("settings", Action::Settings),
            ("halt", Action::Halt),
            ("quit", Action::Quit),
            ("privacy", Action::Privacy),
        ] {
            let _ = ctx.run(Default::default(), |ctx| {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            });
            dispatch(&ctx, &tx, id);
            assert_eq!(rx.try_recv().unwrap(), action);
            let output = ctx.run(Default::default(), |_| {});
            let commands = &output.viewport_output[&ViewportId::ROOT].commands;
            let interactive = !matches!(action, Action::Quit | Action::Privacy);
            assert_eq!(
                commands.contains(&ViewportCommand::Visible(true)),
                interactive
            );
            assert_eq!(commands.contains(&ViewportCommand::Focus), interactive);
        }
        dispatch(&ctx, &tx, "unknown");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn dropdown_sparkline_is_bounded_and_preserves_endpoints() {
        assert_eq!(with_chart("—".into(), &[]), "—");
        let points = (0..100).map(|i| (i, i.into())).collect::<Vec<_>>();
        let text = with_chart("+£7.00".into(), &points);
        let (title, line) = text.split_once('\n').unwrap();
        assert_eq!(title, "+£7.00");
        assert_eq!(line.chars().count(), 16);
        assert!(line.starts_with('▁') && line.ends_with('█'));
        assert_eq!(with_chart("£0.00".into(), &[points[0]; 2]), "£0.00\n▄▄");
    }

    #[test]
    fn native_icons_are_square_with_alpha() {
        for image in [
            icon(),
            decode(include_bytes!("../../ops/desktop/tray.png")),
            decode(include_bytes!("../../ops/desktop/tray-color.png")),
        ] {
            let image = image.unwrap();
            assert_eq!(image.width, image.height);
            assert_eq!(image.rgba.len(), (image.width * image.height * 4) as usize);
            assert!(image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 0));
            assert!(image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
        }
    }
}
