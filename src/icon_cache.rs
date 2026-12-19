//! Caches fetched Roku app icons to disk, keyed by device USN + app ID (the same app
//! ID can be a different app on another device's lineup). Avoids re-fetching on
//! every Fave button render.
//!
//! Icons are cropped to a fixed aspect ratio at save time. `gtk::Picture`
//! content-fit plus `width_request` failed twice: some source images still inflated
//! the button's reported size.

use std::path::PathBuf;

/// Matches `FAVE_BUTTON_WIDTH`/`FAVE_BUTTON_HEIGHT` in `ui/window.rs` (both 4:3,
/// like Roku logo proportions). A 160×120 file targeting a 120×90 display size
/// still inflated the button, since `width_request`/`height_request` did not
/// constrain `gtk::Picture`'s reported size; the file's pixel dimensions have to
/// match the target.
const ICON_WIDTH: u32 = 96;
const ICON_HEIGHT: u32 = 72;

fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(base.join("ralf").join("app-icons"))
}

fn cached_path(usn: &str, app_id: &str) -> Option<PathBuf> {
    let dir = cache_dir()?;
    // App/USN values are alphanumeric in every sample from Roku; sanitized as a
    // filesystem path component regardless.
    let safe = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    };
    // Extension is .png for every file: all are re-encoded to PNG by the crop.
    Some(dir.join(format!("{}-{}.png", safe(usn), safe(app_id))))
}

/// Returns the cached file path if this icon has been fetched.
pub fn get(usn: &str, app_id: &str) -> Option<PathBuf> {
    let path = cached_path(usn, app_id)?;
    path.exists().then_some(path)
}

/// Crops to the `ICON_WIDTH`:`ICON_HEIGHT` aspect ratio (as `ContentFit::Cover` does
/// at display time) and re-encodes as PNG. Returns `None` on undecodable image data;
/// the caller falls back to the raw bytes.
fn crop_to_aspect(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return None;
    }

    let target_ratio = ICON_WIDTH as f64 / ICON_HEIGHT as f64;
    let source_ratio = w as f64 / h as f64;

    let (crop_w, crop_h) = if source_ratio > target_ratio {
        // Source is wider than the target: crop the sides, keep height.
        let crop_w = ((h as f64 * target_ratio).round() as u32).min(w).max(1);
        (crop_w, h)
    } else {
        // Source is taller than or matches the target: crop top/bottom, keep width.
        let crop_h = ((w as f64 / target_ratio).round() as u32).min(h).max(1);
        (w, crop_h)
    };

    let x = (w - crop_w) / 2;
    let y = (h - crop_h) / 2;
    let cropped = img.crop_imm(x, y, crop_w, crop_h);
    let resized = cropped.resize_exact(ICON_WIDTH, ICON_HEIGHT, image::imageops::FilterType::Lanczos3);

    let mut out = Vec::new();
    resized
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// Writes fetched icon bytes to the cache after `crop_to_aspect`, returning the
/// path.
pub fn save(usn: &str, app_id: &str, bytes: &[u8]) -> Option<PathBuf> {
    let path = cached_path(usn, app_id)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    let processed = crop_to_aspect(bytes).unwrap_or_else(|| bytes.to_vec());
    std::fs::write(&path, &processed).ok()?;
    Some(path)
}
