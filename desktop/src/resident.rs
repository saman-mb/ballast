//! The system menu sends intents to the desktop. It never talks to the engine.
mod login;
#[cfg(test)]
mod tests;

use crate::Desk;
pub use login::autostart;
use rune::{
    App, AppHandle, CloseResponse, Tray, TrayError, TrayEvent, TrayIcon, TrayItem, TraySpec,
};

const APP_ICON: &[u8] = include_bytes!("../../ops/desktop/ballast.png");
const TRAY_TEMPLATE: &[u8] = include_bytes!("../../ops/desktop/tray.png");
const TRAY_COLOR: &[u8] = include_bytes!("../../ops/desktop/tray-color.png");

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

impl Action {
    fn from_id(id: &str) -> Option<Self> {
        match id {
            "open" => Some(Self::Open),
            "ask" => Some(Self::Ask),
            "activity" => Some(Self::Activity),
            "halt" => Some(Self::Halt),
            "settings" => Some(Self::Settings),
            "quit" => Some(Self::Quit),
            "privacy" => Some(Self::Privacy),
            _ => None,
        }
    }

    fn wakes_window(self) -> bool {
        !matches!(self, Self::Privacy | Self::Quit)
    }
}

pub struct Resident {
    tray: Tray,
    readout: Readout,
}

fn can_hide(host: Option<bool>) -> bool {
    host == Some(true)
}

fn close(host: Option<bool>, tx: &mut rune::Tx) -> CloseResponse {
    if !can_hide(host) {
        tx.quit();
    }
    CloseResponse::Close
}

/// Install on the main thread, before the first window. A missing system tray
/// is a supported window-only configuration, including for login launches.
pub fn configure(app: App<Desk>, background: bool) -> App<Desk> {
    let _ = rune::set_app_icon(APP_ICON);
    let handle = app.handle();
    let Ok(mut resident) = Resident::new(handle.clone(), background) else {
        return app;
    };
    let app = if background && resident.available() {
        app.windowless()
    } else {
        app.keep_running()
    };
    handle.update(move |desk, _| {
        resident.set_private(desk.prefs.privacy);
        desk.tray = Some(resident);
    });
    app.on_close_request(|desk, tx| {
        close(
            desk.tray
                .as_ref()
                .and_then(|resident| resident.tray.host_shown()),
            tx,
        )
    })
}

fn tray_icon() -> Result<TrayIcon, TrayError> {
    if cfg!(target_os = "macos") {
        Ok(TrayIcon::from_png_resized(TRAY_TEMPLATE, 22)?
            .with_representation(TrayIcon::from_png_resized(TRAY_TEMPLATE, 44)?)
            .template(true))
    } else {
        let mut icon = TrayIcon::from_png(TRAY_COLOR)?;
        for size in [16, 20, 24, 32, 48] {
            icon = icon.with_representation(TrayIcon::from_png_resized(TRAY_COLOR, size)?);
        }
        Ok(icon)
    }
}

fn dispatch(handle: &AppHandle<Desk>, event: TrayEvent) {
    let (action, token) = match event {
        TrayEvent::Menu(id) => {
            let Some(action) = Action::from_id(&id) else {
                return;
            };
            (action, Tray::take_activation_token())
        }
        TrayEvent::Activate { token } => (Action::Open, token),
        TrayEvent::HostChanged(shown) => {
            if !shown {
                // Never strand a closed window if Explorer or the panel goes away.
                handle.show();
            }
            // Refresh the close behaviour described in Settings.
            handle.update(|_, _| {});
            return;
        }
        _ => return,
    };
    if action.wakes_window() {
        match token {
            Some(token) => handle.activate(token),
            None => handle.open(),
        }
    }
    handle.update(move |desk, tx| desk.menu(action, tx));
}

impl Resident {
    fn new(handle: AppHandle<Desk>, background: bool) -> Result<Self, TrayError> {
        let readout = Readout::default();
        let spec = TraySpec::new("dev.ballast.desktop", "Ballast", tray_icon()?)
            .tooltip("Ballast · Connecting…")
            .menu(readout.menu())
            .menu_on_primary_click(true);
        let (ready, resolved) = std::sync::mpsc::sync_channel(1);
        let tray = Tray::new(spec, move |event| {
            if matches!(event, TrayEvent::HostChanged(_)) {
                let _ = ready.try_send(());
            }
            dispatch(&handle, event);
        })?;
        // Linux resolves the StatusNotifierItem host asynchronously. Only a
        // background launch waits for the initial probe, never a running UI.
        if background && tray.host_shown().is_none() {
            let _ = resolved.recv_timeout(std::time::Duration::from_secs(1));
        }
        Ok(Self { tray, readout })
    }

    pub fn available(&self) -> bool {
        can_hide(self.tray.host_shown())
    }

    pub fn update(&mut self, summary: &str, health: &str, private: bool) {
        if self.readout.update(summary, health, private) {
            self.publish();
        }
    }

    /// Redact immediately, even when no new engine snapshot is due.
    pub fn set_private(&mut self, private: bool) {
        if self.readout.private != private {
            self.readout.private = private;
            self.publish();
        }
    }

    fn publish(&self) {
        let tooltip = self.readout.tooltip();
        self.tray.set_title(self.readout.title());
        self.tray.set_accessibility_label(&tooltip);
        self.tray.set_tooltip(tooltip);
        self.tray.set_menu(self.readout.menu());
    }
}

struct Readout {
    summary: String,
    health: String,
    private: bool,
}

impl Default for Readout {
    fn default() -> Self {
        Self {
            summary: "Ballast".into(),
            health: "Connecting…".into(),
            private: false,
        }
    }
}

impl Readout {
    fn update(&mut self, summary: &str, health: &str, private: bool) -> bool {
        if self.summary == summary && self.health == health && self.private == private {
            return false;
        }
        summary.clone_into(&mut self.summary);
        health.clone_into(&mut self.health);
        self.private = private;
        true
    }

    fn summary(&self) -> &str {
        if self.private {
            "Hidden"
        } else {
            &self.summary
        }
    }

    fn title(&self) -> &str {
        self.summary().lines().next().unwrap_or_default()
    }

    fn tooltip(&self) -> String {
        format!("Ballast · {}\n{}", self.title(), self.health)
    }

    fn menu(&self) -> Vec<TrayItem> {
        vec![
            TrayItem::action("summary", self.summary().replace('\n', "   ")).enabled(false),
            TrayItem::action("health", &self.health).enabled(false),
            TrayItem::Separator,
            TrayItem::action("open", "Open Ballast"),
            TrayItem::action("ask", "Ask Ballast…"),
            TrayItem::action("activity", "Activity"),
            TrayItem::Separator,
            TrayItem::action("halt", "Halt trading…"),
            TrayItem::check("privacy", "Privacy mode", self.private),
            TrayItem::action("settings", "Settings…"),
            TrayItem::Separator,
            TrayItem::action("quit", "Quit Ballast Desktop"),
        ]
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
