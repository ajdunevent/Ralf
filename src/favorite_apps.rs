//! Persists per-device Fave button assignments: which Roku app, if any, each Fave
//! slot launches (see `ui/window.rs`'s Fave grid). Keyed by device USN since app
//! lineups differ between devices.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

pub const SLOT_COUNT: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FavoriteApp {
    pub app_id: String,
    pub name: String,
}

/// usn -> `SLOT_COUNT` entries, `None` = unset ("Fave N").
type Store = HashMap<String, Vec<Option<FavoriteApp>>>;

fn store_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("ralf").join("favorite_apps.json"))
}

fn load_store() -> Store {
    let Some(path) = store_path() else {
        return HashMap::new();
    };
    let Ok(data) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    serde_json::from_str(&data).unwrap_or_default()
}

fn save_store(store: &Store) {
    let Some(path) = store_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(data) = serde_json::to_string_pretty(store) {
        let _ = std::fs::write(&path, data);
    }
}

/// This device's Fave slots: `SLOT_COUNT` entries, `None` for unconfigured slots or
/// a device with no Faves.
pub fn load(usn: &str) -> Vec<Option<FavoriteApp>> {
    let mut slots = load_store().remove(usn).unwrap_or_default();
    slots.resize(SLOT_COUNT, None);
    slots
}

pub fn set_slot(usn: &str, slot: usize, app: Option<FavoriteApp>) {
    if slot >= SLOT_COUNT {
        return;
    }
    let mut store = load_store();
    let entry = store
        .entry(usn.to_string())
        .or_insert_with(|| vec![None; SLOT_COUNT]);
    entry.resize(SLOT_COUNT, None);
    entry[slot] = app;
    save_store(&store);
}

/// Drops this device's Fave assignments. Called with `saved_devices::remove` so a
/// later device with this USN doesn't inherit stale assignments.
pub fn remove(usn: &str) {
    let mut store = load_store();
    store.remove(usn);
    save_store(&store);
}
