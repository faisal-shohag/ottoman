//! Tray icon, menu and toast notifications. Lives on the main thread (tray-icon needs its message loop).

use std::sync::Arc;

use tauri_winrt_notification::{Scenario, Toast};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

use crate::safety::Approvals;

pub const TOOLTIP: &str = "Ottoman (Ctrl+Shift+Space to talk)";

pub struct Tray {
    icon: TrayIcon,
    pub talk: MenuItem,
    pub stop: MenuItem,
    pub approve: MenuItem,
    pub decline: MenuItem,
    pub folder: MenuItem,
    pub settings: MenuItem,
    pub clear: MenuItem,
    pub quit: MenuItem,
}

fn icon() -> Result<Icon, String> {
    let img = image::load_from_memory(include_bytes!("../assets/tray.png")).map_err(|e| e.to_string())?.to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).map_err(|e| e.to_string())
}

impl Tray {
    pub fn new() -> Result<Self, String> {
        let talk = MenuItem::new("Start talking (Ctrl+Shift+Space)", true, None);
        let stop = MenuItem::new("Stop", true, None);
        let approve = MenuItem::new("Approve", false, None);
        let decline = MenuItem::new("Decline", false, None);
        let folder = MenuItem::new("Open Pictures\\Ottoman", true, None);
        let settings = MenuItem::new("Settings…", true, None);
        let clear = MenuItem::new("New conversation", true, None);
        let quit = MenuItem::new("Quit", true, None);
        let sep = PredefinedMenuItem::separator();
        let menu = Menu::with_items(&[
            &talk,
            &stop,
            &sep,
            &approve,
            &decline,
            &PredefinedMenuItem::separator(),
            &folder,
            &settings,
            &clear,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|e| e.to_string())?;
        let icon = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip(TOOLTIP).with_icon(icon()?).build().map_err(|e| e.to_string())?;
        Ok(Self { icon, talk, stop, approve, decline, folder, settings, clear, quit })
    }

    pub fn status(&self, s: &str) {
        // Windows caps tray tooltips at 127 characters.
        let text: String = format!("Ottoman: {s}").chars().take(127).collect();
        let _ = self.icon.set_tooltip(Some(text));
    }

    pub fn mic(&self, on: bool) {
        self.talk.set_text(if on { "Stop talking (Ctrl+Shift+Space)" } else { "Start talking (Ctrl+Shift+Space)" });
    }

    pub fn approval(&self, pending: bool) {
        self.approve.set_enabled(pending);
        self.decline.set_enabled(pending);
    }
}

pub fn menu_events() -> &'static tray_icon::menu::MenuEventReceiver {
    MenuEvent::receiver()
}

pub fn toast(text: &str) {
    let _ = Toast::new(Toast::POWERSHELL_APP_ID).title("Ottoman").text1(text).show();
}

/// Approval toast with Approve / Decline buttons; the tray menu and the user's voice answer it too.
pub fn approval_toast(summary: &str, approvals: Arc<Approvals>) {
    let r = Toast::new(Toast::POWERSHELL_APP_ID)
        .title("Ottoman asks: OK to do this?")
        .text1(summary)
        .text2("Say yes or no, or use the buttons.")
        .scenario(Scenario::Reminder)
        .add_button("Approve", "approve")
        .add_button("Decline", "decline")
        .on_activated(move |action| {
            match action.as_deref() {
                Some("approve") => approvals.resolve(true),
                Some("decline") => approvals.resolve(false),
                _ => {}
            }
            Ok(())
        })
        .show();
    if let Err(e) = r {
        tracing::warn!("approval toast failed: {e}");
    }
}
