//! The answer a translating backend gives a Messages client: the events of its
//! stream, and the whole message. [`super::responses`] (Codex, Grok) and
//! [`super::gemini`] decide WHAT an answer holds; how it looks on the Anthropic
//! wire is written here, once.

use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BlockKind {
    Text,
    Thinking,
    ToolUse,
}

impl BlockKind {
    /// The `delta` that adds `piece` to a block of this kind.
    pub(super) fn delta(self, piece: &str) -> Value {
        match self {
            Self::Text => json!({"type": "text_delta", "text": piece}),
            Self::Thinking => json!({"type": "thinking_delta", "thinking": piece}),
            Self::ToolUse => json!({"type": "input_json_delta", "partial_json": piece}),
        }
    }
}

/// A `thinking` block, unsigned when `signature` is `None` or empty: the
/// Anthropic path removes such a block when the client sends it back
/// (`strip_foreign_thinking`).
pub(super) fn thinking(text: &str, signature: Option<&str>) -> Value {
    let mut block = json!({"type": "thinking", "thinking": text});
    if let Some(signature) = signature {
        block["signature"] = signature.into();
    }
    block
}

pub(super) fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

/// A message id llmux makes up: `msg_<tag>_<ulid>`.
pub(super) fn message_id(tag: &str) -> String {
    format!("msg_{tag}_{}", ulid::Ulid::new().to_string().to_lowercase())
}

/// The message object, whole or as `message_start` opens it.
pub(super) fn message(
    id: &str,
    model: &str,
    content: Vec<Value>,
    stop_reason: Option<&str>,
    usage: Value,
) -> Value {
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage,
    })
}

/// Append one event, named after the `type` of its data.
pub(super) fn event(out: &mut Vec<u8>, data: &Value) {
    let name = data["type"].as_str().unwrap_or_default();
    out.extend_from_slice(format!("event: {name}\ndata: {data}\n\n").as_bytes());
}

pub(super) fn message_start(out: &mut Vec<u8>, id: &str, model: &str, usage: Value) {
    let message = message(id, model, Vec::new(), None, usage);
    event(out, &json!({"type": "message_start", "message": message}));
}

pub(super) fn block_start(out: &mut Vec<u8>, index: usize, block: Value) {
    event(
        out,
        &json!({"type": "content_block_start", "index": index, "content_block": block}),
    );
}

pub(super) fn block_delta(out: &mut Vec<u8>, index: usize, delta: Value) {
    event(
        out,
        &json!({"type": "content_block_delta", "index": index, "delta": delta}),
    );
}

/// A block that is known whole. Clients read the input of a call from its delta.
pub(super) fn whole_block(out: &mut Vec<u8>, index: usize, block: &Value) {
    let mut start = block.clone();
    let input = start.get_mut("input").map(Value::take);
    if let Some(input) = input {
        start["input"] = json!({});
        block_start(out, index, start);
        block_delta(out, index, BlockKind::ToolUse.delta(&input.to_string()));
    } else {
        block_start(out, index, start);
    }
    event(out, &json!({"type": "content_block_stop", "index": index}));
}

pub(super) fn signature(out: &mut Vec<u8>, index: usize, signature: &str) {
    block_delta(
        out,
        index,
        json!({"type": "signature_delta", "signature": signature}),
    );
}

/// `message_delta` and `message_stop`. `safeguards` answers the client's
/// `dangerous_tool_use` safeguard ([`unavailable_safeguard_results`]).
pub(super) fn message_end(
    out: &mut Vec<u8>,
    stop_reason: &str,
    safeguards: Option<Value>,
    usage: Value,
) {
    let mut delta = json!({"stop_reason": stop_reason, "stop_sequence": null});
    if let Some(results) = safeguards {
        delta["safeguard_results"] = results;
    }
    event(
        out,
        &json!({"type": "message_delta", "delta": delta, "usage": usage}),
    );
    event(out, &json!({"type": "message_stop"}));
}

pub(super) fn error(out: &mut Vec<u8>, kind: &str, message: &str) {
    event(
        out,
        &json!({"type": "error", "error": {"type": kind, "message": message}}),
    );
}

/// The per-call `reason` on a translated backend's `unavailable` tool use: no
/// reviewer exists behind this backend. Must never be `"truncated"` (the
/// client does not fall back to its local classifier for it) or `"refused"`
/// (the client takes its policy-refusal block path).
const SAFEGUARD_UNAVAILABLE_REASON: &str = "unsupported";

/// The `safeguard_results` answer to a `dangerous_tool_use` safeguard: the
/// review is `available`, and each tool use in `ids` is per-call
/// `unavailable` with [`SAFEGUARD_UNAVAILABLE_REASON`].
///
/// Two levels, two meanings. Behind a gateway Claude Code latches the WHOLE
/// session to local classification when `safeguard_results` is missing, a
/// tool id is absent from the map, or the session-level `status` is
/// `unavailable` — so silence from a translated backend turns server-side
/// review off for every later turn, the Anthropic ones included. A per-call
/// `unavailable` (reason neither `"truncated"` nor `"refused"`) does not
/// latch: the client's local classifier decides just that call, and the
/// rest of the session keeps server review. A per-call `skipped` is NOT
/// equivalent — measured live on Claude Code 2.1.286/2.1.287, the client
/// treats it as "gave no verdict" and denies the action. No reviewer ever
/// saw these calls, so never fabricate an `evaluated` verdict.
pub(super) fn unavailable_safeguard_results<'a>(ids: impl IntoIterator<Item = &'a str>) -> Value {
    let tool_uses: serde_json::Map<String, Value> = ids
        .into_iter()
        .map(|id| {
            (
                id.to_string(),
                json!({"type": "unavailable", "reason": SAFEGUARD_UNAVAILABLE_REASON}),
            )
        })
        .collect();
    json!([{
        "type": "dangerous_tool_use",
        "status": {"type": "available", "tool_uses": tool_uses},
    }])
}
