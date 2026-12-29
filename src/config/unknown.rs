//! The keys of `llmux.json` this version does not know.
//!
//! llmux versions share the file (a stable daemon, a preview CLI), and a save
//! writes all of it from [`Config`], which holds only what this version can
//! read. What it cannot read is taken over from the file, or the older version
//! would delete the settings of the newer one.

use serde::Deserialize as _;
use serde_json::Value;

use super::Config;

/// `config` as JSON, with the unknown keys of `file` at the places they had.
/// `None` when it has none: then `config` is written as it is.
pub(super) fn keep(file: &str, config: &Config) -> Result<Option<Value>, serde_json::Error> {
    let mut file: Value = serde_json::from_str(file)?;
    drop_retired(&mut file);
    // What this version reads from the file and would write back. A key that
    // is missing here is unknown, or at its default and means nothing.
    let known = serde_json::to_value(Config::deserialize(&file)?)?;
    let mut saved = serde_json::to_value(config)?;
    Ok(merge(&file, &known, &mut saved).then_some(saved))
}

/// Take out the keys llmux retired itself, each at the place it had: no
/// version reads them any more, so they go with the next save.
fn drop_retired(file: &mut Value) {
    fn drop_key(section: &mut Value, key: &str) {
        if let Some(section) = section.as_object_mut() {
            section.remove(key);
        }
    }
    drop_key(file, "event");
    if let Some(scheduler) = file.get_mut("scheduler") {
        drop_key(scheduler, "five_hour_max");
    }
    if let Some(Value::Object(accounts)) = file.get_mut("account_limits") {
        for limits in accounts.values_mut() {
            drop_key(limits, "five_hour_max");
        }
    }
}

/// Copy into `saved` what `file` has and `known` lacks; returns whether there
/// was anything. What `known` has and `saved` lacks was removed on purpose: it
/// stays away, with the unknown keys inside it.
fn merge(file: &Value, known: &Value, saved: &mut Value) -> bool {
    let mut found = false;
    match (file, known, saved) {
        (Value::Object(file), Value::Object(known), Value::Object(saved)) => {
            for (key, value) in file {
                match (known.get(key), saved.get_mut(key)) {
                    (Some(known), Some(saved)) => found |= merge(value, known, saved),
                    (None, None) => {
                        saved.insert(key.clone(), value.clone());
                        found = true;
                    }
                    _ => {}
                }
            }
        }
        // Entries move when another one is added or removed, so each saved
        // entry takes from the one of the file with the same identity.
        (Value::Array(file), Value::Array(known), Value::Array(saved)) => {
            for saved in saved {
                let same = identity(saved).and_then(|id| {
                    file.iter()
                        .zip(known)
                        .find(|(_, known)| identity(known) == Some(id))
                });
                if let Some((file, known)) = same {
                    found |= merge(file, known, saved);
                }
            }
        }
        _ => {}
    }
    found
}

/// What names an entry of a list: `id` for client keys and event banners,
/// `name` for accounts, `digest` for retired secrets.
fn identity(entry: &Value) -> Option<&str> {
    ["id", "name", "digest"]
        .iter()
        .find_map(|key| entry.get(key))
        .and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::AccountConfig;

    /// `file` loaded, changed and saved by this version.
    fn save(file: &Value, change: impl FnOnce(&mut Config)) -> Option<Value> {
        let mut config = Config::deserialize(file).expect("loads");
        change(&mut config);
        keep(&file.to_string(), &config).expect("a file that loads")
    }

    fn key(id: &str, extra: Value) -> Value {
        let mut key = json!({"id": id, "name": "same name", "key_prefix": "lmk-x",
            "key_digest": "sha256:0", "created_at_ms": 1});
        for (name, value) in extra.as_object().expect("object") {
            key[name] = value.clone();
        }
        key
    }

    #[test]
    fn a_file_without_unknown_keys_is_written_as_before() {
        let file = serde_json::to_value(Config::default()).expect("json");
        assert_eq!(save(&file, |c| c.email_anonymous = true), None);
        // A known key at its default is not an unknown one with a value.
        let file = json!({"accounts": [], "scheduler": {}});
        assert_eq!(save(&file, |_| {}), None);
    }

    /// Each entry keeps its own, also when the list got shorter and the
    /// entries share a display name.
    #[test]
    fn list_entries_keep_their_unknown_keys_when_others_are_removed() {
        let file = json!({"client_keys": [
            key("k-1", json!({"color": "red"})),
            key("k-2", json!({})),
            key("k-3", json!({"color": "blue",
                "retired_digests": [{"digest": "sha256:9", "retired_at_ms": 1, "why": "leak"}]})),
        ]});
        let saved = save(&file, |c| drop(c.client_keys.remove(0))).expect("unknown keys");
        let keys = &saved["client_keys"];
        assert_eq!(keys.as_array().map(Vec::len), Some(2));
        assert!(keys[0].get("color").is_none(), "{keys}");
        assert_eq!(keys[1]["color"], "blue");
        assert_eq!(keys[1]["retired_digests"][0]["why"], "leak");
    }

    /// The same one level down: a retired secret has no name, only its digest.
    #[test]
    fn a_retired_secret_keeps_its_unknown_keys_when_an_older_one_goes() {
        let retired =
            |digest: &str, why: &str| json!({"digest": digest, "retired_at_ms": 1, "why": why});
        let secrets = json!([retired("sha256:1", "leak"), retired("sha256:2", "routine")]);
        let file = json!({"client_keys": [key("k-1", json!({"retired_digests": secrets}))]});
        let saved = save(&file, |c| {
            c.client_keys[0].retired_digests.remove(0);
        })
        .expect("unknown keys");
        let left = &saved["client_keys"][0]["retired_digests"];
        assert_eq!(*left, json!([retired("sha256:2", "routine")]));
    }

    /// Accounts have no id: the name is what stays when a login replaces the
    /// rest or the list changes.
    #[test]
    fn an_account_keeps_its_unknown_keys_by_name() {
        let account =
            |name: &str, token: &str| json!({"name": name, "type": "apikey", "api_key": token});
        let (mut a, b) = (account("a", "1"), account("b", "2"));
        a["note"] = json!("a only");
        let file = json!({"accounts": [a, b]});
        let relogin = AccountConfig::deserialize(account("a", "3")).expect("account");
        let saved = save(&file, |c| {
            c.accounts.swap(0, 1);
            c.accounts[1] = relogin;
        })
        .expect("unknown keys");
        assert!(saved["accounts"][0].get("note").is_none(), "{saved}");
        assert_eq!(saved["accounts"][1]["note"], "a only");
        assert_eq!(saved["accounts"][1]["api_key"], "3");
    }

    /// Keeping what is unknown must not bring back what was removed.
    #[test]
    fn a_removed_setting_stays_removed_with_everything_in_it() {
        let file = json!({
            "account_limits": {"a": {"seven_day_max": 0.5, "new": 1}, "b": {"new": 2}},
            "scheduler": {"save_until": 1_800_000_000u64, "new": 3},
        });
        let saved = save(&file, |c| {
            c.account_limits.remove("a");
            c.scheduler.save_until = None;
        })
        .expect("unknown keys");
        assert_eq!(saved["account_limits"], json!({"b": {"new": 2}}));
        assert!(saved["scheduler"].get("save_until").is_none());
        assert_eq!(saved["scheduler"]["new"], 3);
    }

    #[test]
    fn a_retired_key_goes_with_the_next_save() {
        let account = json!({"name": "a", "type": "apikey", "api_key": "1", "event": "new"});
        let file = json!({
            "event": {"id": "x"},
            "scheduler": {"five_hour_max": 0.5},
            "account_limits": {"a": {"five_hour_max": 0.4, "seven_day_max": 0.7}},
            "accounts": [account],
        });
        let saved = save(&file, |_| {}).expect("one unknown key");
        assert!(saved.get("event").is_none());
        assert!(saved["scheduler"].get("five_hour_max").is_none());
        assert_eq!(
            saved["account_limits"],
            json!({"a": {"seven_day_max": 0.7}})
        );
        // Only where it was: the same name elsewhere is a setting of its own.
        assert_eq!(saved["accounts"][0]["event"], "new");
    }
}
