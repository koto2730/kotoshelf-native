//! API tokens are kept in the OS credential store (Windows Credential
//! Manager, macOS Keychain, Linux Secret Service) via the `keyring` crate -
//! which needs its platform features enabled in `Cargo.toml`, otherwise it
//! silently uses an in-memory mock that forgets everything on exit.
//!
//! The store is only accessed when there is a token to read or write: on
//! Linux even a probe makes GNOME Keyring ask the user to unlock it. A value
//! that can't be stored stays in the config file, so it is never lost.

use std::collections::HashMap;

use keyring::{Entry, Error};

const SERVICE_NAME: &str = "kotoshelf";
const LEGACY_SERVICE_NAME: &str = "kotoshelf-native";

/// The credential store could not be accessed (missing, locked, cancelled…).
#[derive(Debug)]
struct Unavailable;

trait TokenStore {
    fn get(&self, key: &str) -> Result<Option<String>, Unavailable>;
    fn set(&self, key: &str, value: &str) -> Result<(), Unavailable>;
    fn delete(&self, key: &str) -> Result<(), Unavailable>;
}

/// The real OS store, under `service` (plus the older service name, which is
/// only read as a fallback and cleared on delete).
struct Keyring {
    service: &'static str,
    legacy_service: &'static str,
}

const KEYRING: Keyring = Keyring { service: SERVICE_NAME, legacy_service: LEGACY_SERVICE_NAME };

impl Keyring {
    fn read(service: &str, key: &str) -> Result<Option<String>, Unavailable> {
        match Entry::new(service, key).map_err(|_| Unavailable)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(Error::NoEntry) => Ok(None),
            Err(_) => Err(Unavailable),
        }
    }

    fn remove(service: &str, key: &str) -> Result<(), Unavailable> {
        match Entry::new(service, key).map_err(|_| Unavailable)?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(_) => Err(Unavailable),
        }
    }
}

impl TokenStore for Keyring {
    fn get(&self, key: &str) -> Result<Option<String>, Unavailable> {
        match Self::read(self.service, key)? {
            Some(value) => Ok(Some(value)),
            None => Self::read(self.legacy_service, key),
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<(), Unavailable> {
        Entry::new(self.service, key).map_err(|_| Unavailable)?.set_password(value).map_err(|_| Unavailable)
    }

    fn delete(&self, key: &str) -> Result<(), Unavailable> {
        Self::remove(self.service, key)?;
        Self::remove(self.legacy_service, key)
    }
}

/// Fills in the values that the config file leaves empty from the keyring.
/// Plain-text values from the file are returned as they are.
pub fn sync_tokens_on_load(config_tokens: HashMap<String, String>) -> HashMap<String, String> {
    load_from(&KEYRING, config_tokens)
}

/// Stores the tokens in the keyring and returns what to write to the config
/// file: `""` for each stored token, the value itself if it couldn't be stored.
pub fn prepare_tokens_for_save(tokens: &HashMap<String, String>) -> HashMap<String, String> {
    save_to(&KEYRING, tokens)
}

/// Removes the stored secret of every token the user removed or emptied.
/// `old` is the in-memory map before the edit, `new` the edited one.
pub fn delete_cleared_tokens(old: &HashMap<String, String>, new: &HashMap<String, String>) {
    delete_cleared_from(&KEYRING, old, new);
}

fn load_from(store: &dyn TokenStore, mut tokens: HashMap<String, String>) -> HashMap<String, String> {
    for (key, value) in tokens.iter_mut().filter(|(k, v)| !k.is_empty() && v.is_empty()) {
        match store.get(key) {
            Ok(Some(stored)) => *value = stored,
            Ok(None) => {}
            // Don't ask the user again for each remaining token.
            Err(Unavailable) => break,
        }
    }
    tokens
}

fn save_to(store: &dyn TokenStore, tokens: &HashMap<String, String>) -> HashMap<String, String> {
    let mut disk_tokens = tokens.clone();
    // An empty value may just mean it could not be loaded, so it never
    // overwrites what the keyring holds.
    for (key, value) in disk_tokens.iter_mut().filter(|(k, v)| !k.is_empty() && !v.is_empty()) {
        if store.set(key, value).is_err() {
            break;
        }
        value.clear();
    }
    disk_tokens
}

fn delete_cleared_from(store: &dyn TokenStore, old: &HashMap<String, String>, new: &HashMap<String, String>) {
    // Only tokens whose value was actually loaded: a value that is empty in
    // `old` may still exist in a locked keyring.
    for (key, _) in old.iter().filter(|(k, v)| !k.is_empty() && !v.is_empty()) {
        let cleared = new.get(key).is_none_or(|v| v.is_empty());
        if cleared && store.delete(key).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct FakeStore {
        secrets: RefCell<HashMap<String, String>>,
        broken: bool,
        calls: Cell<usize>,
    }

    impl FakeStore {
        fn access(&self) -> Result<(), Unavailable> {
            self.calls.set(self.calls.get() + 1);
            if self.broken { Err(Unavailable) } else { Ok(()) }
        }
    }

    impl TokenStore for FakeStore {
        fn get(&self, key: &str) -> Result<Option<String>, Unavailable> {
            self.access()?;
            Ok(self.secrets.borrow().get(key).cloned())
        }
        fn set(&self, key: &str, value: &str) -> Result<(), Unavailable> {
            self.access()?;
            self.secrets.borrow_mut().insert(key.into(), value.into());
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<(), Unavailable> {
            self.access()?;
            self.secrets.borrow_mut().remove(key);
            Ok(())
        }
    }

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn no_tokens_never_touches_the_store() {
        let store = FakeStore::default();
        load_from(&store, map(&[]));
        save_to(&store, &map(&[]));
        delete_cleared_from(&store, &map(&[]), &map(&[]));
        assert_eq!(store.calls.get(), 0);
    }

    #[test]
    fn save_then_load_round_trips_through_the_store() {
        let store = FakeStore::default();
        let disk = save_to(&store, &map(&[("a", "secret")]));
        assert_eq!(disk, map(&[("a", "")]));
        assert_eq!(load_from(&store, disk), map(&[("a", "secret")]));
    }

    #[test]
    fn unavailable_store_keeps_values_and_asks_once() {
        let store = FakeStore { broken: true, ..Default::default() };
        let tokens = map(&[("a", "1"), ("b", "2")]);
        assert_eq!(save_to(&store, &tokens), tokens);
        assert_eq!(store.calls.get(), 1);

        load_from(&store, map(&[("a", ""), ("b", "")]));
        assert_eq!(store.calls.get(), 2);
    }

    #[test]
    fn secrets_are_deleted_only_when_the_user_cleared_or_removed_them() {
        let store = FakeStore::default();
        store.secrets.borrow_mut().insert("a".into(), "secret".into());

        // Not loaded (still empty): saving or removing must leave it alone.
        save_to(&store, &map(&[("a", "")]));
        delete_cleared_from(&store, &map(&[("a", "")]), &map(&[("a", "")]));
        delete_cleared_from(&store, &map(&[("a", "")]), &map(&[]));
        assert!(store.secrets.borrow().contains_key("a"));

        // Emptied by the user.
        delete_cleared_from(&store, &map(&[("a", "secret")]), &map(&[("a", "")]));
        assert!(!store.secrets.borrow().contains_key("a"));

        // Row removed (or renamed) by the user.
        store.secrets.borrow_mut().insert("a".into(), "secret".into());
        delete_cleared_from(&store, &map(&[("a", "secret")]), &map(&[("b", "secret")]));
        assert!(!store.secrets.borrow().contains_key("a"));
    }

    /// Touches the real OS credential store (under a test-only service name),
    /// so it only runs on request: `cargo test -- --ignored`. Fails if the
    /// `keyring` platform features are missing (mock store).
    #[test]
    #[ignore]
    fn real_keyring_persists_across_separate_entries() {
        let store = Keyring { service: "kotoshelf-test", legacy_service: "kotoshelf-test-legacy" };
        store.set("probe", "value-1").expect("set");
        assert_eq!(store.get("probe").expect("get"), Some("value-1".to_string()));
        store.delete("probe").expect("delete");
        assert_eq!(store.get("probe").expect("get after delete"), None);
    }
}
