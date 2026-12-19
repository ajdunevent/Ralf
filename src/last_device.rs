//! Persists the USN of the device whose remote was opened last, so the app reopens
//! to it on launch. Kept apart from `saved_devices.rs`: a device can be saved
//! without being opened, and the last-opened one can be removed from the saved list,
//! after which `get()` resolves to nothing (see `ui/window.rs`).

use std::path::PathBuf;

fn last_device_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("ralf").join("last_device.txt"))
}

/// The USN of the last-opened device, if recorded. `None` if reading fails, e.g. a
/// missing file on first run.
pub fn get() -> Option<String> {
    let path = last_device_path()?;
    let usn = std::fs::read_to_string(path).ok()?;
    let trimmed = usn.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Records `usn` as the last-opened device. Called on every open
/// (`saved_devices_page`'s row-activated handler) so the value survives an abrupt
/// close.
pub fn set(usn: &str) {
    let Some(path) = last_device_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, usn);
}
