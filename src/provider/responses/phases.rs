//! Claude Code echoes text-block start fields, not later deltas or stops.
//! A block may start before its phase is known. Resolve its opaque reference
//! on replay without buffering the answer or keeping any transcript text.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use ulid::Ulid;

use crate::provider::responses_request::PHASE_FIELD;

const CAPACITY: usize = 4096;

#[derive(Default)]
pub(crate) struct LatePhases(Mutex<BTreeMap<Ulid, Entry>>);

struct Entry {
    fingerprint: [u8; 32],
    phase: String,
}

pub(crate) struct PhaseSession {
    cache: Arc<LatePhases>,
    scope: [u8; 32],
}

impl std::fmt::Debug for PhaseSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PhaseSession")
    }
}

impl PhaseSession {
    pub(crate) fn new(cache: Arc<LatePhases>, (tenant, session): (String, String)) -> Self {
        let scope = Sha256::digest(serde_json::json!([tenant, session]).to_string()).into();
        Self { cache, scope }
    }

    fn fingerprint(&self, text: &str) -> [u8; 32] {
        Sha256::new()
            .chain_update(self.scope)
            .chain_update(text)
            .finalize()
            .into()
    }

    pub(super) fn remember(&self, id: Ulid, text: &str, phase: &str) {
        let entry = Entry {
            fingerprint: self.fingerprint(text),
            phase: phase.to_owned(),
        };
        if let Ok(mut entries) = self.cache.0.lock() {
            entries.insert(id, entry);
            // ULIDs sort by creation time. Eviction or a restart leaves the
            // phase unset, never inferred from the surrounding messages.
            if entries.len() > CAPACITY {
                entries.pop_first();
            }
        }
    }

    fn lookup(&self, block: &Value) -> Option<String> {
        let id = block
            .get(PHASE_FIELD)?
            .as_str()?
            .strip_prefix("ref:")?
            .parse::<Ulid>()
            .ok()?;
        let fingerprint = self.fingerprint(block.get("text")?.as_str()?);
        let entries = self.cache.0.lock().ok()?;
        let entry = entries.get(&id)?;
        (entry.fingerprint == fingerprint).then(|| entry.phase.clone())
    }

    /// Restore the original provider-qualified label. `replay_phase` still
    /// checks it against the provider chosen for each attempt.
    pub(crate) fn restore(&self, body: &mut Value) -> bool {
        let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
            return false;
        };
        let mut changed = false;
        for message in messages.iter_mut().filter(|m| m["role"] == "assistant") {
            let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
                continue;
            };
            for block in blocks.iter_mut().filter(|b| b["type"] == "text") {
                if let Some(phase) = self.lookup(block) {
                    block[PHASE_FIELD] = Value::String(phase);
                    changed = true;
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn references_are_scoped_to_the_unchanged_assistant_text_and_bounded() {
        let cache = Arc::new(LatePhases::default());
        let session = |t: &str, s: &str| PhaseSession::new(cache.clone(), (t.into(), s.into()));
        let source = session("t", "s");
        let id = Ulid::from(1u128);
        source.remember(id, "check", "codex:commentary");
        let text = json!({"type":"text","text":"check","llmux_phase":format!("ref:{id}")});
        let mut body = json!({"messages":[{"role":"user","content":[text]},
            {"role":"assistant","content":[text,{"type":"tool_use","input":text}]}]});
        assert!(!session("other", "s").restore(&mut body));
        assert!(!session("t", "other").restore(&mut body));
        body["messages"][1]["content"][0]["text"] = json!("modified");
        assert!(!source.restore(&mut body));
        body["messages"][1]["content"][0] = text.clone();
        assert!(source.restore(&mut body));
        assert_eq!(
            body["messages"][1]["content"][0][PHASE_FIELD],
            "codex:commentary"
        );
        assert_eq!(body["messages"][0]["content"][0], text);
        assert_eq!(body["messages"][1]["content"][1]["input"], text);
        for n in 2..=CAPACITY + 1 {
            source.remember(Ulid::from(n as u128), "check", "grok:final_answer");
        }
        assert_eq!(cache.0.lock().unwrap().len(), CAPACITY);
        assert!(source.lookup(&text).is_none());
    }
}
