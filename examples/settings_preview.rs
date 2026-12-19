//! Opens the Settings window on its own (no tray, no Gemini session), for working on its look.
//! `cargo run --example settings_preview`. Saving writes the real config. The dropdowns look classic here: only
//! ottoman.exe carries the Common Controls 6 manifest.

use std::sync::{Arc, Mutex};

use ottoman::{config::Config, settings};
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, TranslateMessage};

fn main() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _guard = rt.enter();
    let _ = dotenvy::dotenv();
    settings::show(Arc::new(Mutex::new(Config::load())));
    let mut msg = MSG::default();
    // SAFETY: a plain message loop on this thread, which owns the window.
    unsafe {
        while settings::is_open() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !settings::dialog_message(&mut msg) {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            settings::pump();
        }
    }
}
