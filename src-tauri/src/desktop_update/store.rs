//! The dismissed Desktop versions in `settings.json` (D6, amendment 8): a set, so a version
//! dismissed on one channel stays dismissed after switching away and back.

use crate::hosts::local::SettingStore;
use serde_json::Value;

/// The set of dismissed Desktop versions (an array of version strings).
pub const DISMISSED_KEY: &str = "update_dismissed_desktop_versions";
/// Written by Desktops before slice 3 when the update dialog was closed.
pub const LEGACY_KEY: &str = "last_seen_update_version";

/// The dismissed versions, in the order they were dismissed. Entries that are not strings
/// are ignored.
pub fn dismissed(store: Option<&dyn SettingStore>) -> Vec<String> {
    store
        .and_then(|s| s.get(DISMISSED_KEY))
        .and_then(|v| match v {
            Value::Array(a) => Some(
                a.into_iter()
                    .filter_map(|e| e.as_str().map(str::to_string))
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default()
}

/// Whether `version` was dismissed (compared as semver, so equal spellings match).
pub fn is_dismissed(store: Option<&dyn SettingStore>, version: &str) -> bool {
    let want = semver::Version::parse(version).ok();
    dismissed(store)
        .iter()
        .any(|d| match (&want, semver::Version::parse(d)) {
            (Some(w), Ok(d)) => *w == d,
            _ => d == version,
        })
}

/// Add `version` to the set and save it. Versions at or below `installed` can never be
/// offered again and are pruned; nothing else is ever forgotten (amendment 18).
pub fn dismiss(
    store: Option<&dyn SettingStore>,
    version: &str,
    installed: &semver::Version,
) -> Result<(), String> {
    let v = semver::Version::parse(version).map_err(|e| format!("not a version: {e}"))?;
    let store = store.ok_or("the settings cannot be saved")?;
    let before = dismissed(Some(store));
    let mut all: Vec<String> = before
        .iter()
        .filter(|d| semver::Version::parse(d).is_ok_and(|d| d.cmp_precedence(installed).is_gt()))
        .cloned()
        .collect();
    if !is_dismissed(Some(store), version) {
        all.push(v.to_string());
    } else if all.len() == before.len() {
        return Ok(());
    }
    store.set_saved(DISMISSED_KEY, Value::from(all))
}

/// Once, at start: seed the set from the legacy key when the set is unset and the legacy
/// value is a version, then remove the legacy key (nothing reads it any more).
pub fn migrate(store: Option<&dyn SettingStore>) -> Result<(), String> {
    let Some(store) = store else {
        return Ok(());
    };
    let Some(legacy) = store.get(LEGACY_KEY) else {
        return Ok(());
    };
    if store.get(DISMISSED_KEY).is_none() {
        if let Some(v) = legacy
            .as_str()
            .and_then(|s| semver::Version::parse(s.trim()).ok())
        {
            store.set_saved(DISMISSED_KEY, Value::from(vec![v.to_string()]))?;
        }
    }
    store.delete_saved(LEGACY_KEY)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// An in-memory `settings.json`.
    #[derive(Default)]
    pub struct Mem(pub Mutex<HashMap<String, Value>>);

    impl SettingStore for Mem {
        fn get(&self, key: &str) -> Option<Value> {
            self.0.lock().unwrap().get(key).cloned()
        }
        fn set_saved(&self, key: &str, value: Value) -> Result<(), String> {
            self.0.lock().unwrap().insert(key.into(), value);
            Ok(())
        }
        fn delete_saved(&self, key: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
    }

    fn mem(pairs: &[(&str, Value)]) -> Mem {
        let m = Mem::default();
        for (k, v) in pairs {
            m.0.lock().unwrap().insert(k.to_string(), v.clone());
        }
        m
    }

    #[test]
    fn migration_unset_valid_invalid_both() {
        let unset = mem(&[]);
        migrate(Some(&unset)).unwrap();
        assert!(unset.0.lock().unwrap().is_empty());

        let valid = mem(&[(LEGACY_KEY, Value::from("1.6.0-rjw.91"))]);
        migrate(Some(&valid)).unwrap();
        assert_eq!(valid.get(LEGACY_KEY), None);
        assert_eq!(dismissed(Some(&valid)), ["1.6.0-rjw.91"]);
        assert!(is_dismissed(Some(&valid), "1.6.0-rjw.91"));

        let invalid = mem(&[(LEGACY_KEY, Value::from("v-latest"))]);
        migrate(Some(&invalid)).unwrap();
        assert_eq!(invalid.get(LEGACY_KEY), None);
        assert_eq!(invalid.get(DISMISSED_KEY), None);

        let both = mem(&[
            (LEGACY_KEY, Value::from("1.6.0-rjw.91")),
            (DISMISSED_KEY, serde_json::json!(["1.6.0-rjw.95"])),
        ]);
        migrate(Some(&both)).unwrap();
        assert_eq!(both.get(LEGACY_KEY), None);
        assert_eq!(dismissed(Some(&both)), ["1.6.0-rjw.95"]);

        migrate(None).unwrap();
    }

    #[test]
    fn dismiss_persists_and_matches_only_equal_versions() {
        let m = mem(&[]);
        dismiss(Some(&m), "1.6.0-rjw.91", &old()).unwrap();
        dismiss(Some(&m), "1.6.0-rjw.91", &old()).unwrap();
        assert_eq!(dismissed(Some(&m)), ["1.6.0-rjw.91"]);
        assert!(is_dismissed(Some(&m), "1.6.0-rjw.91"));
        assert!(!is_dismissed(Some(&m), "1.6.0-rjw.92"));
        assert!(!is_dismissed(Some(&m), "1.6.0-rjw.9"));
        assert!(dismiss(Some(&m), "not a version", &old()).is_err());
        assert!(dismiss(None, "1.6.0-rjw.92", &old()).is_err());
    }

    /// Amendment 8: stable → dev → stable with both offers dismissed keeps both.
    #[test]
    fn dismissals_survive_channel_switches() {
        let m = mem(&[]);
        dismiss(Some(&m), "1.6.0-rjw.91", &old()).unwrap(); // stable offer
        dismiss(Some(&m), "1.6.0-rjw.91.dev.2612051200", &old()).unwrap(); // dev offer
        assert!(is_dismissed(Some(&m), "1.6.0-rjw.91"));
        assert!(is_dismissed(Some(&m), "1.6.0-rjw.91.dev.2612051200"));
    }

    /// Amendment 18: only versions at or below the installed one are pruned, however many
    /// others there are.
    #[test]
    fn only_versions_at_or_below_the_installed_one_are_pruned() {
        let m = mem(&[]);
        for i in 0..40 {
            dismiss(Some(&m), &format!("1.6.0-rjw.{i}"), &old()).unwrap();
        }
        assert_eq!(dismissed(Some(&m)).len(), 40);
        let installed = semver::Version::parse("1.6.0-rjw.20").unwrap();
        dismiss(Some(&m), "1.6.0-rjw.45", &installed).unwrap();
        let d = dismissed(Some(&m));
        assert_eq!(d.len(), 20, "{d:?}");
        assert_eq!(d[0], "1.6.0-rjw.21");
        assert!(is_dismissed(Some(&m), "1.6.0-rjw.39"));
        assert!(is_dismissed(Some(&m), "1.6.0-rjw.45"));
        assert!(!is_dismissed(Some(&m), "1.6.0-rjw.20"));
    }

    fn old() -> semver::Version {
        semver::Version::parse("0.1.0").unwrap()
    }
}
