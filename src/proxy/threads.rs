//! Plan only the new messages of a Claude conversation.
//!
//! Claude Code sends the whole conversation on every turn. The Messages API
//! can keep it instead ([message threads], beta): a request creates a thread,
//! and the next one names the previous response and carries only what came
//! after it. Claude Code has code for this but sends none of it through
//! llmux (2.1.357), so llmux does it for the client.
//!
//! The client never sees a thread. It sends whole conversations and gets
//! ordinary answers; when a thread cannot be continued, the same request goes
//! out again as a whole conversation before anything reaches the client.
//!
//! # When a request continues a thread
//!
//! Only when everything up to its last assistant message is exactly what llmux
//! saw go by: the request it relayed plus the answer it got back, byte for
//! byte apart from the differences listed at [`hash_block`]. The proof is a
//! running hash over the messages, together with everything a thread holds
//! fixed ([`fixed_fields`]), the tenant and the account. A client that edits
//! its history, switches model or compacts simply does not match, and its
//! request goes out whole.
//!
//! [message threads]: https://platform.claude.com/docs/en/build-with-claude/message-threads

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

use crate::config::{AccountCredential, ClaudeThreads, DEFAULT_UPSTREAM};
use crate::proxy::sse::EventBuffer;
use crate::scheduler::AccountId;

const BETA: &str = "message-threads-2026-08-12";
const BETA_HEADER: &str = "anthropic-beta";

/// Below this a whole conversation is cheap to send and a thread saves nothing.
const MIN_BODY_BYTES: usize = 32 * 1024;
/// The API keeps a thread for five minutes after its last answer. Measured on
/// 2026-12-24: after 4 minutes it goes on, after 6 it is gone, with a 5-minute
/// and a 1-hour prompt cache alike. Asking later would only cost a round trip.
const MAX_AGE: Duration = Duration::from_secs(5 * 60);
/// Conversations remembered at once. An entry is about 200 bytes.
const MAX_ENTRIES: usize = 4096;
/// Keep at least this much of a streamed answer to read it back, whatever the
/// raw log keeps.
pub const ANSWER_BYTES: usize = 8 * 1024 * 1024;
/// Failed continues in a row after which a conversation is sent without a
/// thread: the API may be unable to store it ("a very large one, for example").
const MAX_STRIKES: u8 = 2;

type Hash = [u8; 32];

/// What llmux knows about the conversation that ends with one answer.
struct Entry {
    account: AccountId,
    /// The answer to continue from; `None` when this conversation is sent
    /// without a thread.
    message_id: Option<String>,
    strikes: u8,
    at: Instant,
}

/// The conversations that can be continued, by the hash of everything up to
/// and including their last answer. In memory only: after a restart each
/// conversation is sent whole once.
#[derive(Default)]
pub struct Threads {
    entries: Mutex<HashMap<Hash, Entry>>,
    continued: AtomicU64,
    whole: AtomicU64,
    refused: AtomicU64,
    client_bytes: AtomicU64,
    sent_bytes: AtomicU64,
}

/// One request, read once: which conversation it carries on and which one it
/// leaves behind.
pub struct Turn {
    body: Map<String, Value>,
    /// Hash up to and including the last assistant message.
    before: Option<Hash>,
    /// Index of the first message after it.
    new_from: usize,
    /// Running hash over the whole request; the answer completes it.
    whole: Sha256,
}

/// How a turn goes out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Only the new messages, after this answer.
    Continue { after: String, strikes: u8 },
    /// The whole conversation, kept by the API for the next turn.
    Create { strikes: u8 },
    /// The whole conversation, as the client sent it.
    Whole,
}

/// Whether requests on this account may use a thread.
///
/// Another server than Anthropic's may ignore the `thread` field. The model
/// would then answer a continued turn without the conversation, and nobody
/// would see an error. So another `upstream` has a setting of its own.
pub fn wanted(setting: ClaudeThreads, credential: &AccountCredential, upstream: &str) -> bool {
    let anthropic = upstream.trim_end_matches('/') == DEFAULT_UPSTREAM;
    match setting {
        ClaudeThreads::Subscriptions => {
            anthropic && matches!(credential, AccountCredential::Oauth { .. })
        }
        ClaudeThreads::All => anthropic,
        ClaudeThreads::AnyUpstream => true,
        ClaudeThreads::Off => false,
    }
}

/// Request kinds ([`crate::proxy::classify`]) that ask something on the side.
/// They carry a copy of a conversation that goes on without them, so they must
/// neither use up its thread (an answer can be continued once) nor start one.
fn on_the_side(kind: Option<&str>) -> bool {
    matches!(
        kind,
        Some(
            "security"
                | "summary"
                | "audit"
                | "title"
                | "suggest"
                | "status"
                | "quota"
                | "recap"
                | "progress"
        )
    )
}

impl Turn {
    /// Read a Messages request that is about to go to Anthropic. `None` when a
    /// thread cannot or should not carry it.
    pub fn read(
        body: &[u8],
        headers: &HeaderMap,
        kind: Option<&str>,
        tenant: Option<&str>,
    ) -> Option<Self> {
        if body.len() < MIN_BODY_BYTES || on_the_side(kind) {
            return None;
        }
        let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(body) else {
            return None;
        };
        if !supported(&body) {
            return None;
        }
        let messages = body.get("messages")?.as_array()?;
        let last_answer = messages.iter().rposition(|m| m["role"] == "assistant");
        let new_from = last_answer.map_or(0, |i| i + 1);
        if new_from == messages.len() {
            // A resumed `pause_turn` or a prefill: neither is worth a thread.
            return None;
        }
        let mut hash = Sha256::new();
        fixed_fields(&mut hash, &body, headers, tenant);
        let mut before = None;
        for (index, message) in messages.iter().enumerate() {
            hash_message(&mut hash, message);
            if Some(index) == last_answer {
                before = Some(hash.clone().finalize().into());
            }
        }
        Some(Self {
            before,
            new_from,
            whole: hash,
            body,
        })
    }

    /// The body to send in place of `whole`, the body this turn was read from.
    /// `None` when `whole` itself goes out.
    pub fn body(&self, send: &Plan, whole: &Bytes) -> Option<Bytes> {
        match send {
            Plan::Whole => None,
            Plan::Create { .. } => with_field(whole, br#""thread":{"type":"create"},"#),
            Plan::Continue { after, .. } => {
                let messages = self.body["messages"].as_array()?;
                let mut new = messages[self.new_from..].to_vec();
                if !new.iter().any(|m| breakpoint(m).is_some()) {
                    // The client put its cache breakpoint on a message the API
                    // already holds. Without one here the new messages would
                    // never be written to the prompt cache.
                    let held = messages[..self.new_from].iter().rev();
                    if let Some(mark) = held.into_iter().find_map(breakpoint) {
                        set_breakpoint(&mut new, mark);
                    }
                }
                // `system` and `tools` stay with the thread; sending either is
                // an error.
                let mut body: Map<String, Value> = self
                    .body
                    .iter()
                    .filter(|(name, _)| !matches!(name.as_str(), "messages" | "system" | "tools"))
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                body.insert("messages".into(), Value::Array(new));
                body.insert(
                    "thread".into(),
                    json!({ "type": "continue", "previous_message_id": after }),
                );
                serde_json::to_vec(&body).ok().map(Bytes::from)
            }
        }
    }

    /// Drop the conversation; the hashes stay.
    pub fn release(&mut self) {
        self.body = Map::new();
    }

    /// The hash of the conversation once `answer` is part of it.
    fn after(&self, answer: &[Value]) -> Hash {
        let mut hash = self.whole.clone();
        hash_message(
            &mut hash,
            &json!({ "role": "assistant", "content": answer }),
        );
        hash.finalize().into()
    }
}

impl Threads {
    /// A request the API took: what the client sent and what went upstream.
    pub fn count_answered(&self, plan: &Plan, client_bytes: usize, sent_bytes: usize) {
        let kind = match plan {
            Plan::Continue { .. } => &self.continued,
            Plan::Create { .. } | Plan::Whole => &self.whole,
        };
        kind.fetch_add(1, Ordering::Relaxed);
        self.client_bytes
            .fetch_add(client_bytes as u64, Ordering::Relaxed);
        self.sent_bytes
            .fetch_add(sent_bytes as u64, Ordering::Relaxed);
    }

    /// The API refused a request llmux had changed. Its bytes went up too.
    pub fn count_refused(&self, sent_bytes: usize) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        self.sent_bytes
            .fetch_add(sent_bytes as u64, Ordering::Relaxed);
    }

    /// The counters since the daemon started, for `/llmux/status`. Without them
    /// a client that changes how it repeats an answer would quietly end every
    /// thread.
    pub fn counts(&self) -> Value {
        let read = |n: &AtomicU64| n.load(Ordering::Relaxed);
        json!({
            "continued": read(&self.continued),
            "sent_whole": read(&self.whole),
            "refused": read(&self.refused),
            "client_bytes": read(&self.client_bytes),
            "sent_bytes": read(&self.sent_bytes),
        })
    }

    /// Decide how `turn` goes out on `account`. An answer can be continued only
    /// once, but it stays known until [`Self::forget`]: when this attempt breaks
    /// off, the client's next one continues it again. The API then goes on, or
    /// refuses in a few bytes when the first attempt did reach it. Sending the
    /// whole conversation right away would put megabytes on a line that has just
    /// failed.
    pub fn plan(&self, turn: &Turn, account: &AccountId, now: Instant) -> Plan {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let usable = |entry: &&Entry| {
            entry.account == *account && now.saturating_duration_since(entry.at) < MAX_AGE
        };
        let known = turn.before.and_then(|key| entries.get(&key));
        match known.filter(usable) {
            Some(Entry {
                message_id: Some(after),
                strikes,
                ..
            }) => Plan::Continue {
                after: after.clone(),
                strikes: *strikes,
            },
            Some(_) => Plan::Whole,
            None => Plan::Create { strikes: 0 },
        }
    }

    /// The answer before `turn` cannot be continued any more: it has a next one,
    /// or the API refused.
    pub fn forget(&self, turn: &Turn, account: &AccountId) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(before) = &turn.before {
            if entries.get(before).is_some_and(|e| e.account == *account) {
                entries.remove(before);
            }
        }
    }

    /// Remember the conversation `answer` completes, so the next turn can go on
    /// from it.
    pub fn record(
        &self,
        turn: &Turn,
        account: &AccountId,
        send: &Plan,
        answer: Answer,
        now: Instant,
    ) {
        let (threaded, strikes) = match send {
            Plan::Whole => (false, 0),
            Plan::Create { strikes } => (true, *strikes),
            Plan::Continue { .. } => (true, 0),
        };
        self.forget(turn, account);
        self.insert(
            turn.after(&answer.content),
            Entry {
                account: account.clone(),
                message_id: threaded.then_some(answer.id),
                strikes,
                at: now,
            },
        );
    }

    fn insert(&self, key: Hash, entry: Entry) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= MAX_ENTRIES {
            let now = entry.at;
            entries.retain(|_, e| now.saturating_duration_since(e.at) < MAX_AGE);
            if entries.len() >= MAX_ENTRIES {
                let oldest = entries.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| *k);
                if let Some(oldest) = oldest {
                    entries.remove(&oldest);
                }
            }
        }
        entries.insert(key, entry);
    }
}

/// How to send a turn again after a 400 or 404 to a request on a thread. These
/// errors come before the model runs, so nothing was used or stored.
///
/// A thread that is gone starts over. Any other refusal may be about what llmux
/// changed, so the client's own request goes out before the client sees an
/// error: a request that works without llmux must work through it.
pub fn after_refusal(sent: &Plan, body: &[u8]) -> Plan {
    let Plan::Continue { strikes, .. } = sent else {
        return Plan::Whole;
    };
    let body = serde_json::from_slice::<Value>(body).unwrap_or_default();
    let code = body
        .pointer("/error/details/error_code")
        .and_then(Value::as_str);
    let (starts_over, strikes) = match code {
        // An earlier attempt reached the API and its answer got lost. That says
        // something about the line and nothing about the conversation.
        Some("thread_already_continued" | "thread_continue_in_flight") => (true, *strikes),
        Some("thread_not_found" | "thread_fingerprint_mismatch") => (true, strikes + 1),
        _ => (false, strikes + 1),
    };
    if starts_over && strikes < MAX_STRIKES {
        Plan::Create { strikes }
    } else {
        Plan::Whole
    }
}

/// Add the beta value every request of a thread must carry.
pub fn add_beta(headers: &mut HeaderMap) {
    let mut values = betas(headers);
    values.push(BETA);
    if let Ok(value) = HeaderValue::from_str(&values.join(",")) {
        headers.insert(BETA_HEADER, value);
    }
}

/// The beta values of a request. A client may spread them over several lines.
fn betas(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all(BETA_HEADER)
        .iter()
        .filter_map(|line| line.to_str().ok())
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect()
}

/// A finished answer that a next turn can go on from.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    id: String,
    content: Vec<Value>,
}

impl Answer {
    /// From a response body, streamed or not. `None` for an error, for an answer
    /// without its end, and for one that must not be continued.
    pub fn read(body: &[u8], streamed: bool) -> Option<Self> {
        if streamed {
            Self::from_events(body)
        } else {
            let message = serde_json::from_slice::<Value>(body).ok()?;
            let id = message.get("id")?.as_str()?.to_string();
            let content = message.get("content")?.as_array()?.clone();
            can_go_on(message["stop_reason"].as_str(), &message["usage"])
                .then_some(Self { id, content })
        }
    }

    fn from_events(body: &[u8]) -> Option<Self> {
        let mut id = None;
        let mut blocks: Vec<(u64, Value, String)> = Vec::new();
        let mut stop_reason = None;
        let mut usage = Value::Null;
        let mut finished = false;
        for event in EventBuffer::new().push(body) {
            let data = event.lines().find_map(|l| l.strip_prefix("data:"))?;
            let event = serde_json::from_str::<Value>(data.trim()).ok()?;
            match event["type"].as_str()? {
                "message_start" => id = event["message"]["id"].as_str().map(str::to_string),
                "content_block_start" => blocks.push((
                    event["index"].as_u64()?,
                    event["content_block"].clone(),
                    String::new(),
                )),
                "content_block_delta" => {
                    let index = event["index"].as_u64()?;
                    let (_, block, input) = blocks.iter_mut().find(|(i, ..)| *i == index)?;
                    apply_delta(block, input, &event["delta"])?;
                }
                "message_delta" => {
                    stop_reason = event["delta"]["stop_reason"].as_str().map(str::to_string);
                    usage = event["usage"].clone();
                }
                "message_stop" => finished = true,
                "error" => return None,
                _ => {}
            }
        }
        if !finished || !can_go_on(stop_reason.as_deref(), &usage) {
            return None;
        }
        blocks.sort_by_key(|(index, ..)| *index);
        let content = blocks
            .into_iter()
            .map(|(_, mut block, input)| {
                if !input.is_empty() {
                    block["input"] = serde_json::from_str(&input).ok()?;
                }
                Some(block)
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { id: id?, content })
    }
}

/// `None` for a delta this code does not know: the block would be incomplete.
fn apply_delta(block: &mut Value, input: &mut String, delta: &Value) -> Option<()> {
    let field = match delta["type"].as_str()? {
        "text_delta" => "text",
        "thinking_delta" => "thinking",
        "signature_delta" => "signature",
        "input_json_delta" => {
            input.push_str(delta["partial_json"].as_str()?);
            return Some(());
        }
        "citations_delta" => {
            let citation = delta.get("citation")?.clone();
            match block.get_mut("citations").and_then(Value::as_array_mut) {
                Some(list) => list.push(citation),
                None => block["citations"] = json!([citation]),
            }
            return Some(());
        }
        _ => return None,
    };
    let add = delta[field].as_str()?;
    match &mut block[field] {
        Value::String(text) => text.push_str(add),
        missing => *missing = Value::String(add.to_string()),
    }
    Some(())
}

/// A refused answer must be left out of the conversation, one that broke its
/// schema or came from a fallback model is not stored, and a paused turn is
/// resumed in a way of its own.
fn can_go_on(stop_reason: Option<&str>, usage: &Value) -> bool {
    let fallback = usage["iterations"]
        .as_array()
        .is_some_and(|list| list.iter().any(|i| i["type"] == "fallback_message"));
    !fallback
        && matches!(
            stop_reason,
            Some("end_turn" | "tool_use" | "stop_sequence" | "max_tokens")
        )
}

/// Requests the API refuses to put on a thread, or that already use one.
fn supported(body: &Map<String, Value>) -> bool {
    if [
        "thread",
        "fallbacks",
        "compaction",
        "container",
        "mcp_servers",
    ]
    .iter()
    .any(|field| body.contains_key(*field))
    {
        return false;
    }
    // "Context editing except `clear_thinking_20251015` with `keep: "all"`".
    let edits_supported = match body.get("context_management") {
        None | Some(Value::Null) => true,
        Some(management) => management["edits"].as_array().is_some_and(|edits| {
            edits
                .iter()
                .all(|e| e["type"] == "clear_thinking_20251015" && e["keep"] == "all")
        }),
    };
    edits_supported
        && !body["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .any(|block| block["type"] == "compaction" || block["status"] == "running")
        })
}

/// Everything a thread keeps from its first request. A change in any of it
/// starts a new thread.
fn fixed_fields(
    hash: &mut Sha256,
    body: &Map<String, Value>,
    headers: &HeaderMap,
    tenant: Option<&str>,
) {
    hash_str(hash, tenant.unwrap_or_default());
    let mut betas = betas(headers);
    betas.sort_unstable();
    betas.dedup();
    hash_str(hash, &betas.join(","));
    let version = headers
        .get("anthropic-version")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    hash_str(hash, version);
    for field in [
        "model",
        "system",
        "tools",
        "tool_choice",
        "thinking",
        "context_management",
        "output_config",
        "cache_control",
        "speed",
    ] {
        hash_value(hash, body.get(field).unwrap_or(&Value::Null));
    }
}

fn hash_message(hash: &mut Sha256, message: &Value) {
    hash_str(hash, message["role"].as_str().unwrap_or_default());
    if let Some(fields) = message.as_object() {
        for (name, value) in fields {
            if name != "role" && name != "content" {
                hash_str(hash, name);
                hash_value(hash, value);
            }
        }
    }
    hash_content(hash, &message["content"]);
}

/// A plain string is the same content as one text block.
fn hash_content(hash: &mut Sha256, content: &Value) {
    match content {
        Value::String(text) => {
            hash.update(b"[1");
            hash_block(hash, &json!({ "type": "text", "text": text }));
        }
        Value::Array(blocks) => {
            hash.update(b"[");
            hash.update(blocks.len().to_string());
            for block in blocks {
                hash_block(hash, block);
            }
        }
        other => hash_value(hash, other),
    }
}

/// Two differences do not change what the model reads:
///
/// - `cache_control`: the client moves its cache breakpoint forward each turn.
/// - `caller: {"type": "direct"}` on a tool call: the API adds it, and Claude
///   Code leaves it out when it sends the call back.
///
/// A tool's own `input` is hashed as it is, whatever its fields are called.
fn hash_block(hash: &mut Sha256, block: &Value) {
    let Some(fields) = block.as_object() else {
        hash_value(hash, block);
        return;
    };
    hash.update(b"{");
    for (name, value) in fields {
        if name == "cache_control" || (name == "caller" && *value == json!({ "type": "direct" })) {
            continue;
        }
        hash_str(hash, name);
        if name == "content" {
            hash_content(hash, value);
        } else {
            hash_value(hash, value);
        }
    }
    hash.update(b"}");
}

/// Unambiguous: every string carries its length, every container its size.
/// Object keys come sorted (`serde_json` without `preserve_order`).
fn hash_value(hash: &mut Sha256, value: &Value) {
    match value {
        Value::Null => hash.update(b"n"),
        Value::Bool(b) => hash.update(if *b { b"t" } else { b"f" }),
        Value::Number(n) => {
            hash.update(b"#");
            hash_str(hash, &n.to_string());
        }
        Value::String(s) => hash_str(hash, s),
        Value::Array(items) => {
            hash.update(b"[");
            hash.update(items.len().to_string());
            items.iter().for_each(|item| hash_value(hash, item));
        }
        Value::Object(fields) => {
            hash.update(b"{");
            hash.update(fields.len().to_string());
            for (name, value) in fields {
                hash_str(hash, name);
                hash_value(hash, value);
            }
        }
    }
}

fn hash_str(hash: &mut Sha256, text: &str) {
    hash.update(b"\"");
    hash.update((text.len() as u64).to_le_bytes());
    hash.update(text.as_bytes());
}

/// Add a field to a JSON object without writing the rest again.
fn with_field(object: &Bytes, field: &[u8]) -> Option<Bytes> {
    let open = object.iter().position(|b| !b.is_ascii_whitespace())?;
    if object[open] != b'{' {
        return None;
    }
    let mut out = Vec::with_capacity(object.len() + field.len());
    out.extend_from_slice(&object[..=open]);
    out.extend_from_slice(field);
    out.extend_from_slice(&object[open + 1..]);
    Some(Bytes::from(out))
}

fn breakpoint(message: &Value) -> Option<Value> {
    message["content"]
        .as_array()?
        .iter()
        .rev()
        .find_map(|block| block.get("cache_control").filter(|c| !c.is_null()).cloned())
}

/// Put `mark` on the last block that can carry it.
fn set_breakpoint(messages: &mut [Value], mark: Value) {
    for message in messages.iter_mut().rev() {
        if let Value::String(text) = &message["content"] {
            message["content"] = json!([{ "type": "text", "text": text }]);
        }
        let Some(blocks) = message["content"].as_array_mut() else {
            continue;
        };
        let carrier = blocks.iter_mut().rev().find(|b| match b["type"].as_str() {
            Some("text") => b["text"].as_str().is_some_and(|t| !t.trim().is_empty()),
            Some("tool_result" | "image" | "document") => true,
            _ => false,
        });
        if let Some(block) = carrier {
            block["cache_control"] = mark;
            return;
        }
    }
}

#[cfg(test)]
#[path = "threads_tests.rs"]
mod tests;
