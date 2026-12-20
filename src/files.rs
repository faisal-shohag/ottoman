//! Ottoman's own folder, `Pictures\Ottoman`: screenshots, and the only files the agent may upload or paste.

use std::path::{Path, PathBuf};

use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

/// `Pictures\Ottoman`, created if missing.
pub fn ottoman_dir() -> Result<PathBuf, String> {
    // SAFETY: known-folder query; the returned string is copied and freed by `to_string`'s owner (PWSTR from COM).
    let pictures = unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None).map_err(|e| e.message())?;
        let s = p.to_string().map_err(|e| e.to_string());
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s?
    };
    let dir = Path::new(&pictures).join("Ottoman");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Resolves `file` inside `dir`, refusing anything that escapes it (`..`, absolute paths, symlinks out) or does not exist.
/// This is the only way the agent can name a local file, so a page cannot trick it into uploading other files.
pub fn resolve_in(dir: &Path, file: &str) -> Result<PathBuf, String> {
    let root = dir.canonicalize().map_err(|e| e.to_string())?;
    let path = root.join(file).canonicalize().map_err(|_| format!("No file named \"{file}\" in the Ottoman folder."))?;
    if path.parent() != Some(root.as_path()) {
        return Err(format!("\"{file}\" is outside the Ottoman folder; only files directly in it can be used."));
    }
    Ok(path)
}

pub fn resolve(file: &str) -> Result<PathBuf, String> {
    resolve_in(&ottoman_dir()?, file)
}

pub struct Saved {
    pub file: String,
    pub path: String,
}

/// File name for a screenshot: the given name with unsafe characters replaced, or `screenshot-<unix ms>`.
pub fn png_name(name: Option<&str>, stamp_ms: u128) -> String {
    // Keep names to safe characters so they stay inside the folder and are easy to say back.
    let base: String = name
        .map(str::to_string)
        .unwrap_or_else(|| format!("screenshot-{stamp_ms}"))
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    format!("{}.png", base.trim_end_matches(".png"))
}

/// Saves PNG bytes as `Pictures\Ottoman\<name>.png` (timestamped when no name) and optionally copies the image.
pub fn save_png(png: &[u8], name: Option<&str>, copy: bool) -> Result<Saved, String> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let file = png_name(name, stamp);
    let path = ottoman_dir()?.join(&file);
    std::fs::write(&path, png).map_err(|e| e.to_string())?;
    if copy {
        copy_image(&image::load_from_memory(png).map_err(|e| e.to_string())?.to_rgba8())?;
    }
    Ok(Saved { file, path: path.display().to_string() })
}

pub fn copy_image(img: &image::RgbaImage) -> Result<(), String> {
    let data = arboard::ImageData { width: img.width() as usize, height: img.height() as usize, bytes: img.as_raw().into() };
    arboard::Clipboard::new().and_then(|mut c| c.set_image(data)).map_err(|e| format!("Copy to clipboard failed: {e}"))
}

/// Copies an image from the Ottoman folder to the clipboard, so it can be pasted into a chat or editor.
pub fn copy_file(file: &str) -> Result<(), String> {
    let img = image::open(resolve(file)?).map_err(|e| format!("Not an image: {e}"))?.to_rgba8();
    copy_image(&img)
}

/// Text currently on the clipboard, if it holds text (not only an image).
pub fn clipboard_text() -> Option<String> {
    let mut c = arboard::Clipboard::new().ok()?;
    c.get_text().ok().filter(|t| !t.is_empty())
}

/// Files in the Ottoman folder, newest first.
pub fn list_saved() -> Result<Vec<String>, String> {
    let mut files: Vec<_> = std::fs::read_dir(ottoman_dir()?)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.file_name().to_string_lossy().into_owned()))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    Ok(files.into_iter().map(|(_, f)| f).collect())
}

/// PNG bytes of an image.
pub fn png_bytes(img: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// Like [`squared_jpeg`], but first shrinks the image so its longest side is at most `max_side` pixels. Live
/// frames stream once a second, so they are capped; observation screenshots stay full-size.
pub fn squared_jpeg_capped(img: &image::DynamicImage, max_side: u32) -> Result<Vec<u8>, String> {
    let side = img.width().max(img.height());
    if side <= max_side || max_side == 0 {
        return squared_jpeg(img);
    }
    let scaled = img.resize(max_side, max_side, image::imageops::FilterType::Triangle);
    squared_jpeg(&scaled)
}

/// Pads an image to a square (black below or to the right) and encodes it as JPEG, for the model to point at on its
/// 0-1000 grid, which it lays over a square frame.
pub fn squared_jpeg(img: &image::DynamicImage) -> Result<Vec<u8>, String> {
    let rgb = img.to_rgb8();
    let side = rgb.width().max(rgb.height());
    let mut canvas = image::RgbImage::new(side, side);
    image::imageops::replace(&mut canvas, &rgb, 0, 0);
    let mut out = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 70).encode_image(&canvas).map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_in_stays_inside_the_folder() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!("ottoman-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let dir = base.join("Ottoman");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("shot.png"), b"x").unwrap();
        std::fs::write(base.join("secret.txt"), b"x").unwrap();

        assert!(resolve_in(&dir, "shot.png").unwrap().ends_with("shot.png"));
        assert!(resolve_in(&dir, "../secret.txt").is_err());
        assert!(resolve_in(&dir, base.join("secret.txt").to_str().unwrap()).is_err());
        assert!(resolve_in(&dir, "missing.png").is_err());
        assert!(resolve_in(&dir, ".").is_err());
        let _ = std::fs::remove_dir_all(&base); // best-effort: an AV/indexer lock must not fail the test
    }

    #[test]
    fn png_names_are_safe() {
        assert_eq!(png_name(None, 42), "screenshot-42.png");
        assert_eq!(png_name(Some("my shot"), 0), "my-shot.png");
        assert_eq!(png_name(Some("../x.png"), 0), "---x-png.png");
    }

    #[test]
    fn capped_shrinks_to_max_side_and_stays_square() {
        let img = image::DynamicImage::new_rgb8(400, 200);
        let back = image::load_from_memory(&squared_jpeg_capped(&img, 100).unwrap()).unwrap();
        assert_eq!((back.width(), back.height()), (100, 100));
        let small = image::DynamicImage::new_rgb8(40, 20);
        let back = image::load_from_memory(&squared_jpeg_capped(&small, 100).unwrap()).unwrap();
        assert_eq!((back.width(), back.height()), (40, 40), "already under the cap: untouched");
    }

    #[test]
    fn squared_pads_to_square() {
        let img = image::DynamicImage::new_rgb8(40, 20);
        let jpeg = squared_jpeg(&img).unwrap();
        let back = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((back.width(), back.height()), (40, 40));
    }
}
