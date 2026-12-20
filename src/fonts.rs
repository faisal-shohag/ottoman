//! Inter, Ottoman's typeface, embedded in the exe and loaded privately for this process (nothing is installed).
//! `ui(px, weight)` gives the GDI font for the settings window and the orb, falling back to Segoe UI if Inter
//! could not be loaded. Inter is under the SIL Open Font License (assets/fonts/Inter-LICENSE.txt).

use std::sync::OnceLock;

use windows::{
    Win32::Graphics::Gdi::{AddFontMemResourceEx, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET, FONT_QUALITY, HFONT, OUT_DEFAULT_PRECIS},
    core::w,
};

pub(crate) const FILES: [&[u8]; 2] = [include_bytes!("../assets/fonts/Inter-Regular.ttf"), include_bytes!("../assets/fonts/Inter-SemiBold.ttf")];

/// Loads the embedded fonts once; true when Inter is available.
fn loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        FILES.iter().all(|data| {
            let mut count = 0u32;
            // SAFETY: GDI copies the font data and writes the font count (the binding types that out pointer as const); the bytes are 'static anyway. The fonts stay loaded for the process.
            let h = unsafe { AddFontMemResourceEx(data.as_ptr() as _, data.len() as u32, None, (&raw mut count).cast_const()) };
            let ok = !h.is_invalid() && count > 0;
            if !ok {
                tracing::warn!("could not load the Inter font; using Segoe UI");
            }
            ok
        })
    })
}

/// A UI font of `px` pixels (character height) and GDI `weight`, in Inter.
pub fn ui(px: i32, weight: i32, quality: FONT_QUALITY) -> HFONT {
    let face = if loaded() { w!("Inter") } else { w!("Segoe UI") };
    // SAFETY: plain font creation; the caller deletes it.
    unsafe { CreateFontW(-px, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, quality, 0, face) }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Graphics::Gdi::{ANTIALIASED_QUALITY, CreateCompatibleDC, DeleteDC, DeleteObject, GetTextFaceW, SelectObject};

    use super::*;

    #[test]
    fn inter_loads_and_is_selected() {
        assert!(loaded());
        // SAFETY: a memory DC and font that live only for this test.
        unsafe {
            let dc = CreateCompatibleDC(None);
            let font = ui(16, 400, ANTIALIASED_QUALITY);
            let old = SelectObject(dc, font.into());
            let mut name = [0u16; 64];
            let n = GetTextFaceW(dc, Some(&mut name));
            SelectObject(dc, old);
            let _ = DeleteObject(font.into());
            let _ = DeleteDC(dc);
            assert_eq!(String::from_utf16_lossy(&name[..(n.max(1) - 1) as usize]), "Inter");
        }
    }
}
