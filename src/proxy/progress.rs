//! Claude Code shows what each background agent is doing in three to five
//! words, and asks the model for them every half minute. On Anthropic's own
//! address it sends short notes for that. Through any other address, so through
//! llmux, it sends the whole conversation of the agent: several megabytes for
//! five words. This cuts such a request down to the last steps.
//!
//! Measurements: `.prd/34-slow-line-uploads.md`.

use bytes::Bytes;
use serde_json::{json, Map, Value};

/// A smaller request is not worth a change.
const MIN_BODY_BYTES: usize = 64 << 10;
/// So many messages before the question are kept: about four steps.
const KEEP: usize = 8;
/// A longer text is cut to this many characters.
const TEXT: usize = 2000;

/// The same question about the last steps only. `None` when the request is
/// small or does not look like one that can be cut.
pub fn shorten(body: &[u8]) -> Option<Bytes> {
    if body.len() < MIN_BODY_BYTES {
        return None;
    }
    let mut body: Map<String, Value> = serde_json::from_slice(body).ok()?;
    let messages = body.get("messages")?.as_array()?;
    let (question, before) = messages.split_last()?;
    let last_steps = &before[before.len().saturating_sub(KEEP)..];
    // From an answer on, so that every tool result has its call.
    let first = last_steps.iter().position(|m| m["role"] == "assistant")?;
    let mut short = vec![json!({
        "role": "user",
        "content": "[The earlier part of this conversation is left out.]",
    })];
    short.extend(last_steps[first..].iter().filter_map(shorten_message));
    short.push(without_cache_mark(question));
    body.insert("messages".into(), Value::Array(short));
    // Nobody continues this conversation, so storing it would cost for nothing.
    // The marks on `system` and `tools` stay: the agent has stored those.
    body.remove("cache_control");
    serde_json::to_vec(&body).ok().map(Bytes::from)
}

/// `None` when nothing is left of it.
fn shorten_message(message: &Value) -> Option<Value> {
    let content = match &message["content"] {
        Value::String(text) => Value::String(cut(text)),
        Value::Array(blocks) => {
            let blocks: Vec<Value> = blocks.iter().filter_map(shorten_block).collect();
            if blocks.is_empty() {
                return None;
            }
            Value::Array(blocks)
        }
        _ => return None,
    };
    Some(json!({ "role": message["role"], "content": content }))
}

fn shorten_block(block: &Value) -> Option<Value> {
    match block["type"].as_str()? {
        "text" => {
            let text = cut(block["text"].as_str()?);
            (!text.trim().is_empty()).then(|| json!({ "type": "text", "text": text }))
        }
        "tool_use" => {
            let mut block = without_cache_mark(block);
            cut_strings(block.get_mut("input")?);
            Some(block)
        }
        "tool_result" => {
            let mut block = without_cache_mark(block);
            match block.get_mut("content") {
                Some(Value::String(text)) => *text = cut(text),
                Some(Value::Array(parts)) => {
                    for part in parts {
                        *part = shorten_block(part).unwrap_or_else(|| left_out(part));
                    }
                }
                _ => {}
            }
            Some(block)
        }
        "thinking" | "redacted_thinking" => None,
        // Images, documents, tools that ran on the server.
        _ => Some(left_out(block)),
    }
}

fn left_out(block: &Value) -> Value {
    let kind = block["type"].as_str().unwrap_or("content");
    json!({ "type": "text", "text": format!("[{kind} left out]") })
}

fn without_cache_mark(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(fields) = value.as_object_mut() {
        fields.remove("cache_control");
    }
    if let Some(Value::Array(blocks)) = value.get_mut("content") {
        for block in blocks.iter_mut().filter_map(Value::as_object_mut) {
            block.remove("cache_control");
        }
    }
    value
}

fn cut_strings(value: &mut Value) {
    match value {
        Value::String(text) => *text = cut(text),
        Value::Array(items) => items.iter_mut().for_each(cut_strings),
        Value::Object(fields) => fields.values_mut().for_each(cut_strings),
        _ => {}
    }
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(TEXT) {
        Some((end, _)) => format!("{} […]", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(steps: usize) -> Value {
        let mut messages = vec![json!({ "role": "user", "content": "Fix the build." })];
        for step in 0..steps {
            let id = format!("toolu_{step}");
            messages.push(json!({ "role": "assistant", "content": [
                { "type": "thinking", "thinking": "hm", "signature": "s" },
                { "type": "tool_use", "id": id, "name": "Write",
                  "input": { "path": format!("{step}.rs"), "text": "가".repeat(9000) } },
            ]}));
            messages.push(json!({ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": id, "is_error": false,
                  "cache_control": { "type": "ephemeral" }, "content": [
                    { "type": "text", "text": "done" },
                    { "type": "image", "source": { "type": "base64", "data": "A".repeat(90_000) } },
                ]},
            ]}));
        }
        messages.push(json!({ "role": "user", "content": "Describe your most recent action" }));
        json!({
            "model": "claude-opus-5-6",
            "system": [{ "type": "text", "text": "s", "cache_control": { "type": "ephemeral" } }],
            "tools": [{ "name": "Write" }],
            "max_tokens": 128000,
            "messages": messages,
        })
    }

    fn shortened(body: &Value) -> Option<Value> {
        let short = shorten(&serde_json::to_vec(body).expect("json"))?;
        Some(serde_json::from_slice(&short).expect("json"))
    }

    #[test]
    fn only_the_last_steps_go_up() {
        let whole = agent(40);
        let mut short = shortened(&whole).expect("shorter");
        let size = short.to_string().len();
        assert!(size * 50 < whole.to_string().len(), "{size}");
        let messages = short["messages"].take();
        let messages = messages.as_array().expect("messages");
        assert_eq!(messages.len(), 1 + KEEP + 1);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["content"][0]["id"], "toolu_36");
        assert_eq!(messages[1]["content"][0]["input"]["path"], "36.rs");
        assert_eq!(
            messages[8],
            json!({ "role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "toolu_39", "is_error": false, "content": [
                    { "type": "text", "text": "done" },
                    { "type": "text", "text": "[image left out]" },
                ],
            }]})
        );
        assert_eq!(messages[9], whole["messages"][81]);
        let mut rest = whole.clone();
        rest["messages"].take();
        assert_eq!(short, rest, "everything else stays");
    }

    #[test]
    fn every_result_keeps_its_call() {
        // An odd number of messages, so that the last eight begin with a result.
        let mut body = agent(40);
        let messages = body["messages"].as_array_mut().expect("messages");
        messages.insert(81, json!({ "role": "assistant", "content": "One more." }));
        let short = shortened(&body).expect("shorter");
        let text = short["messages"].to_string();
        for step in 0..40 {
            let id = format!("\"toolu_{step}\"");
            assert!(matches!(text.matches(&id).count(), 0 | 2), "{id}");
        }
        assert_eq!(short["messages"][1]["role"], "assistant");
    }

    #[test]
    fn a_request_that_cannot_be_cut_stays() {
        assert!(shorten(b"{}").is_none());
        assert!(shorten(&vec![b'x'; MIN_BODY_BYTES]).is_none(), "no json");
        let mut body = agent(0);
        assert!(shortened(&body).is_none(), "small");
        body["system"] = "s".repeat(MIN_BODY_BYTES).into();
        assert!(shortened(&body).is_none(), "no answer yet");
        body["messages"] = json!([]);
        assert!(shortened(&body).is_none());
    }
}
