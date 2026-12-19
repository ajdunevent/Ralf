//! Persists the user's saved devices, the only thing shown on the main Devices
//! screen. A device is added only when selected on the Discover screen or added by
//! IP. Discovery (`discovery.rs`) is a separate ephemeral search that only calls
//! `contains` to mark already-saved devices.

use crate::discovery::DiscoveredDevice;
use std::path::PathBuf;

fn saved_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("ralf").join("saved_devices.json"))
}

pub fn load() -> Vec<DiscoveredDevice> {
    let Some(path) = saved_path() else {
        return Vec::new();
    };
    let Ok(data) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&data).unwrap_or_default()
}

fn save(devices: &[DiscoveredDevice]) {
    let Some(path) = saved_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(data) = serde_json::to_string_pretty(devices) {
        let _ = std::fs::write(&path, data);
    }
}

pub fn contains(usn: &str) -> bool {
    load().iter().any(|d| d.usn == usn)
}

/// Appends a new device, or updates an already-saved one in place (e.g. a
/// refreshed friendly name), and persists immediately.
///
/// Updating in place matters: `spawn_saved_devices_check` (ui/window.rs) calls this
/// for every device on every 8 s poll, and always pushing to the end undid any
/// drag-reorder on the next poll.
pub fn add(device: DiscoveredDevice) {
    let mut devices = load();
    match devices.iter_mut().find(|d| d.usn == device.usn) {
        Some(existing) => *existing = device,
        None => devices.push(device),
    }
    save(&devices);
}

pub fn remove(usn: &str) {
    let mut devices = load();
    devices.retain(|d| d.usn != usn);
    save(&devices);
}

/// Persists an ordering (by USN) of the saved devices after a drag-reorder. Any USN
/// missing from `order` is appended at the end in its existing relative order.
pub fn reorder(order: &[String]) {
    let mut devices = load();
    devices.sort_by_key(|d| order.iter().position(|usn| usn == &d.usn).unwrap_or(usize::MAX));
    save(&devices);
}
