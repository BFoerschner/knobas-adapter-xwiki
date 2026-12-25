//! Bounded caches kept in the source's `kept_memory` between calls:
//!
//! - **`titles-v1`**: page full name → title, so single-page `refresh()` and
//!   checkpointed sync continuations resolve space names, ancestor titles and
//!   page-link targets without re-listing every page in XWiki.
//! - **`users-v1`**: local user reference (`XWiki.MaraLindqvist`) → optional
//!   display name (`None` caches profiles with no `XWikiUsers` object such as
//!   `XWiki.superadmin`), so incremental syncs and refreshes reuse author
//!   display names without re-querying user profiles.
//!
//! Both caches enforce strict entry and byte caps comfortably below the
//! manifest's `limits.kept_kib` (4096 KiB). Every value kept here is
//! reconstructible from XWiki, so a cache miss or refused write simply falls
//! back to live reads without failing a call.

use std::collections::BTreeMap;

/// Kept-memory key for cached page titles.
pub const TITLES_KEY: &str = "titles-v1";

/// Kept-memory key for cached user display names.
pub const USERS_KEY: &str = "users-v1";

/// Maximum number of page titles kept in memory.
pub const MAX_TITLES_ENTRIES: usize = 15_000;

/// Maximum serialized byte size of the cached titles map (~1.5 MiB).
pub const MAX_TITLES_BYTES: usize = 1_500_000;

/// Maximum number of user display names kept in memory.
pub const MAX_USERS_ENTRIES: usize = 5_000;

/// Maximum serialized byte size of the cached users map (~512 KiB).
pub const MAX_USERS_BYTES: usize = 512_000;

/// Key-value text store backing the adapter's caches.
pub trait Store {
    fn get_text(&self, key: &str) -> Option<String>;
    fn set_text(&self, key: &str, value: &str) -> Result<(), String>;
    fn remove(&self, key: &str);
}

/// The host-managed `kept_memory` store for this source.
pub struct Memory;

impl Store for Memory {
    fn get_text(&self, key: &str) -> Option<String> {
        knobas_adapter_sdk::memory::get_text(key)
    }

    fn set_text(&self, key: &str, value: &str) -> Result<(), String> {
        knobas_adapter_sdk::memory::set_text(key, value)
    }

    fn remove(&self, key: &str) {
        knobas_adapter_sdk::memory::remove(key);
    }
}

/// Read the cached page-title map from `store`, or empty when absent/unreadable.
#[must_use]
pub fn load_titles(store: &dyn Store) -> BTreeMap<String, String> {
    store
        .get_text(TITLES_KEY)
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Persist `titles` into `store`, enforcing [`MAX_TITLES_ENTRIES`] and
/// [`MAX_TITLES_BYTES`]. Space/ancestor home pages (`*.WebHome`) are kept
/// ahead of terminal pages when trimming for size.
pub fn save_titles(store: &dyn Store, titles: &BTreeMap<String, String>) {
    save_titles_bounded(store, titles, MAX_TITLES_ENTRIES, MAX_TITLES_BYTES);
}

/// Persist `titles` with explicit entry and byte caps.
pub fn save_titles_bounded(
    store: &dyn Store,
    titles: &BTreeMap<String, String>,
    max_entries: usize,
    max_bytes: usize,
) {
    if titles.is_empty() || max_entries == 0 || max_bytes < 2 {
        store.remove(TITLES_KEY);
        return;
    }

    let mut bounded = BTreeMap::new();
    // Estimate JSON overhead conservatively: `"k":"v",` (~6 bytes + escaping).
    let mut est_bytes = 2usize; // `{}`

    // Pass 1: space & ancestor home pages first so space/breadcrumb titles
    // always survive even on very large wikis.
    for (full_name, title) in titles {
        if bounded.len() >= max_entries {
            break;
        }
        if is_home(full_name) {
            let cost = entry_bytes(full_name, title);
            if est_bytes + cost <= max_bytes {
                bounded.insert(full_name.clone(), title.clone());
                est_bytes += cost;
            }
        }
    }

    // Pass 2: remaining terminal pages up to the cap.
    for (full_name, title) in titles {
        if bounded.len() >= max_entries {
            break;
        }
        if !is_home(full_name) {
            let cost = entry_bytes(full_name, title);
            if est_bytes + cost <= max_bytes {
                bounded.insert(full_name.clone(), title.clone());
                est_bytes += cost;
            }
        }
    }

    // Final exact serialized-size guard (handles heavy JSON escaping).
    let text = loop {
        let Ok(json) = serde_json::to_string(&bounded) else {
            return;
        };
        if json.len() <= max_bytes || bounded.is_empty() {
            break json;
        }
        // Drop a non-WebHome entry first if available, else the last entry.
        let drop_key = bounded
            .keys()
            .rev()
            .find(|k| !is_home(k))
            .or_else(|| bounded.keys().next_back())
            .cloned();
        if let Some(key) = drop_key {
            bounded.remove(&key);
        } else {
            break json;
        }
    };

    if bounded.is_empty() {
        store.remove(TITLES_KEY);
        return;
    }
    if store.get_text(TITLES_KEY).as_deref() != Some(text.as_str()) {
        let _ = store.set_text(TITLES_KEY, &text);
    }
}

/// Read the cached user display-name map from `store`, or empty when absent.
#[must_use]
pub fn load_users(store: &dyn Store) -> BTreeMap<String, Option<String>> {
    store
        .get_text(USERS_KEY)
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Persist `users` into `store`, enforcing [`MAX_USERS_ENTRIES`] and
/// [`MAX_USERS_BYTES`].
pub fn save_users(store: &dyn Store, users: &BTreeMap<String, Option<String>>) {
    save_users_bounded(store, users, MAX_USERS_ENTRIES, MAX_USERS_BYTES);
}

/// Persist `users` with explicit entry and byte caps.
pub fn save_users_bounded(
    store: &dyn Store,
    users: &BTreeMap<String, Option<String>>,
    max_entries: usize,
    max_bytes: usize,
) {
    if users.is_empty() || max_entries == 0 || max_bytes < 2 {
        store.remove(USERS_KEY);
        return;
    }

    let mut bounded = BTreeMap::new();
    let mut est_bytes = 2usize;

    // Prefer positive display-name hits first, then negative (`None`) hits.
    for pass_some in [true, false] {
        for (user, name) in users {
            if bounded.len() >= max_entries {
                break;
            }
            if name.is_some() != pass_some {
                continue;
            }
            let val_len = name.as_deref().map_or(4, |s| s.len() + 2);
            let cost = user.len() + val_len + 4;
            if est_bytes + cost <= max_bytes {
                bounded.insert(user.clone(), name.clone());
                est_bytes += cost;
            }
        }
    }

    let text = loop {
        let Ok(json) = serde_json::to_string(&bounded) else {
            return;
        };
        if json.len() <= max_bytes || bounded.is_empty() {
            break json;
        }
        let drop_key = bounded
            .iter()
            .rev()
            .find(|(_, v)| v.is_none())
            .map(|(k, _)| k.clone())
            .or_else(|| bounded.keys().next_back().cloned());
        if let Some(key) = drop_key {
            bounded.remove(&key);
        } else {
            break json;
        }
    };

    if bounded.is_empty() {
        store.remove(USERS_KEY);
        return;
    }
    if store.get_text(USERS_KEY).as_deref() != Some(text.as_str()) {
        let _ = store.set_text(USERS_KEY, &text);
    }
}

fn is_home(full_name: &str) -> bool {
    full_name == "WebHome" || full_name.ends_with(".WebHome")
}

fn entry_bytes(key: &str, value: &str) -> usize {
    key.len() + value.len() + 6
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[derive(Default)]
    struct MemStore(RefCell<BTreeMap<String, String>>);

    impl Store for MemStore {
        fn get_text(&self, key: &str) -> Option<String> {
            self.0.borrow().get(key).cloned()
        }

        fn set_text(&self, key: &str, value: &str) -> Result<(), String> {
            self.0.borrow_mut().insert(key.to_owned(), value.to_owned());
            Ok(())
        }

        fn remove(&self, key: &str) {
            self.0.borrow_mut().remove(key);
        }
    }

    #[test]
    fn titles_and_users_round_trip_through_store() {
        let store = MemStore::default();
        let titles = BTreeMap::from([
            ("Tidewater.WebHome".to_owned(), "Tidewater".to_owned()),
            (
                "Tidewater.Engineering.WebHome".to_owned(),
                "Engineering".to_owned(),
            ),
        ]);
        save_titles(&store, &titles);
        assert_eq!(load_titles(&store), titles);

        let users = BTreeMap::from([
            (
                "XWiki.MaraLindqvist".to_owned(),
                Some("Mara Lindqvist".to_owned()),
            ),
            ("XWiki.superadmin".to_owned(), None),
        ]);
        save_users(&store, &users);
        assert_eq!(load_users(&store), users);
    }

    #[test]
    fn titles_cap_prioritizes_webhome_and_enforces_byte_limit() {
        let store = MemStore::default();
        let titles = BTreeMap::from([
            ("Tidewater.WebHome".to_owned(), "Tidewater".to_owned()),
            ("Tidewater.NoteA".to_owned(), "Note A".to_owned()),
            ("Tidewater.NoteB".to_owned(), "Note B".to_owned()),
            ("Tidewater.Eng.WebHome".to_owned(), "Eng".to_owned()),
        ]);
        // Only room for the two WebHome entries.
        let cap = 70;
        save_titles_bounded(&store, &titles, 10, cap);
        let raw = store.get_text(TITLES_KEY).expect("saved");
        assert!(raw.len() <= cap, "serialized len {} > {cap}", raw.len());
        let loaded = load_titles(&store);
        assert!(loaded.contains_key("Tidewater.WebHome"));
        assert!(loaded.contains_key("Tidewater.Eng.WebHome"));
        assert!(!loaded.contains_key("Tidewater.NoteB"));
    }

    #[test]
    fn users_cap_enforces_byte_and_entry_limits() {
        let store = MemStore::default();
        let mut users = BTreeMap::new();
        for i in 0..20 {
            users.insert(
                format!("XWiki.User{i:02}"),
                Some(format!("User Name {i:02}")),
            );
        }
        users.insert("XWiki.superadmin".to_owned(), None);
        save_users_bounded(&store, &users, 5, 160);
        let raw = store.get_text(USERS_KEY).expect("saved");
        assert!(raw.len() <= 160, "serialized len {} > 160", raw.len());
        let loaded = load_users(&store);
        assert!(loaded.len() <= 5);
        assert!(!loaded.contains_key("XWiki.superadmin"));
    }

    #[test]
    fn corrupt_store_json_returns_empty_maps() {
        let store = MemStore::default();
        store.set_text(TITLES_KEY, "{not json").unwrap();
        store.set_text(USERS_KEY, "[1,2,3]").unwrap();
        assert!(load_titles(&store).is_empty());
        assert!(load_users(&store).is_empty());
    }
}
