use super::{mpsc, NativeMenu};
use gtk::{gio, gio::prelude::DBusProxyExt, glib};
use std::time::Duration;

// winit cannot hide or restore a native Wayland window. Prefer XWayland
// when present, otherwise let eframe open a regular Wayland window.
fn has_x11() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty())
}

pub fn configure(options: &mut eframe::NativeOptions) {
    use winit::platform::x11::EventLoopBuilderExtX11;
    if has_x11() {
        options.event_loop_builder = Some(Box::new(|builder| {
            builder.with_x11();
        }));
    }
}

enum Change {
    Text(String, String),
    Privacy(bool),
}

pub(super) struct GtkMenu(mpsc::Sender<Change>);

impl GtkMenu {
    pub(super) fn new() -> Result<Self, String> {
        if !has_x11() {
            return Err("Window mode · System tray requires X11 or XWayland".into());
        }
        // winit doesn't run GTK. Keep the tray and every GTK call on one thread.
        let (tx, rx) = mpsc::channel();
        let (ready, result) = mpsc::channel();
        std::thread::Builder::new()
            .name("ballast-tray".into())
            .spawn(move || {
                let menu = match create() {
                    Ok(menu) => menu,
                    Err(reason) => {
                        let _ = ready.send(Err(reason));
                        return;
                    }
                };
                if ready.send(Ok(())).is_err() {
                    return;
                }
                glib::timeout_add_local(Duration::from_millis(100), move || loop {
                    match rx.try_recv() {
                        Ok(Change::Text(summary, health)) => menu.update(&summary, &health),
                        Ok(Change::Privacy(value)) => menu.set_private(value),
                        Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            gtk::main_quit();
                            return glib::ControlFlow::Break;
                        }
                    }
                });
                gtk::main();
            })
            .map_err(|e| e.to_string())?;
        // libappindicator dynamically loads the desktop's indicator library.
        // If unavailable the worker exits and Ballast stays windowed.
        result
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "No Linux app indicator available".to_owned())??;
        Ok(Self(tx))
    }

    pub(super) fn update(&self, summary: &str, health: &str) {
        let _ = self.0.send(Change::Text(summary.into(), health.into()));
    }

    pub(super) fn set_private(&self, value: bool) {
        let _ = self.0.send(Change::Privacy(value));
    }
}

fn create() -> Result<NativeMenu, String> {
    gtk::init().map_err(|e| e.to_string())?;
    let watcher = gio::DBusProxy::for_bus_sync(
        gio::BusType::Session,
        gio::DBusProxyFlags::DO_NOT_AUTO_START | gio::DBusProxyFlags::DO_NOT_LOAD_PROPERTIES,
        None,
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher",
        gio::Cancellable::NONE,
    )
    .map_err(|e| e.to_string())?;
    if watcher.name_owner().is_none() {
        return Err("Desktop has no system tray host".into());
    }
    NativeMenu::new()
}
