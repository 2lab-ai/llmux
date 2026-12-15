//! Audio input (`.prd/29-audio-input.md`): the formats and limits Codex
//! applies, and the gate that lets audio reach only a model that takes it.
//!
//! Source: openai/codex `codex-rs/utils/audio` and `codex-rs/protocol`
//! (main, read 2026-12-15) and `models.json` @ 219674a394f6 (2026-12-11),
//! where `gpt-6.3-astra` is the one model whose `input_modalities` list
//! `audio`. Which models those are is [`crate::catalog::takes_audio`].
//!
//! Two client shapes carry a clip:
//! - Messages (Claude Code, soma-work): a user-message block
//!   `{"type":"audio","source":{"type":"base64","media_type":…,"data":…}}`.
//!   The Codex translator turns it into `input_audio` with a data URL.
//! - Responses (Codex): `{"type":"input_audio","audio_url":"data:…;base64,…"}`
//!   inside a message item, served natively.

use base64::Engine as _;
use serde_json::{json, Value};

/// Largest decoded clip: Codex's `MAX_PROMPT_AUDIO_INPUT_BYTES`, which
/// "matches the Responses API audio input limit".
pub const MAX_AUDIO_BYTES: usize = 50 * 1024 * 1024;

/// Longest recording Responses accepts (Codex's `MAX_AUDIO_SECONDS`). llmux
/// does not decode audio to measure it: the client measures (soma-work does)
/// and the upstream refuses a longer clip with its own error.
pub const MAX_AUDIO_SECONDS: u64 = 20 * 60;

/// The accepted formats, as a refusal names them.
pub const ACCEPTED_FORMATS: &str = "wav, mp3, m4a, webm, or ogg";

/// Codex's MIME table: every spelling it accepts and the canonical type it
/// sends. Anything else is refused.
pub fn canonical_media_type(media_type: &str) -> Option<&'static str> {
    let media_type = media_type.trim().to_ascii_lowercase();
    let media_type = media_type.split(';').next().unwrap_or("").trim();
    match media_type {
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => Some("audio/wav"),
        "audio/mpeg" | "audio/mp3" => Some("audio/mpeg"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Some("audio/mp4"),
        "audio/webm" => Some("audio/webm"),
        "audio/ogg" => Some("audio/ogg"),
        _ => None,
    }
}

/// Check one base64 clip and return its canonical MIME type. The size is
/// judged from the encoded length first, so an oversized clip is refused
/// without being decoded. The payload never enters an error message.
pub fn check_clip(media_type: &str, data: &str) -> Result<&'static str, String> {
    let canonical = canonical_media_type(media_type).ok_or_else(|| {
        format!("unsupported audio format `{media_type}`; use {ACCEPTED_FORMATS}")
    })?;
    if data.is_empty() {
        return Err("audio data is empty".to_string());
    }
    if data.len() / 4 * 3 > MAX_AUDIO_BYTES + 2 {
        return Err(over_limit());
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| "audio data is not valid base64".to_string())?;
    if decoded.len() > MAX_AUDIO_BYTES {
        return Err(over_limit());
    }
    Ok(canonical)
}

fn over_limit() -> String {
    format!(
        "audio clip exceeds the {} MiB limit",
        MAX_AUDIO_BYTES / (1024 * 1024)
    )
}

/// The `audio_url` data URL Responses takes for a checked clip.
pub fn data_url(canonical: &str, data: &str) -> String {
    format!("data:{canonical};base64,{data}")
}

/// Why a model gets no audio, as the client reads it.
pub fn refusal(model: &str) -> String {
    format!(
        "model `{model}` does not take audio input; send audio only to a model whose \
         input_modalities include \"audio\" (gpt-6.3-astra)"
    )
}

/// The text that stands in for a clip a model cannot take.
pub fn placeholder(model: &str) -> String {
    format!("[audio clip omitted: {model} does not take audio input]")
}

/// What the entry gate does with a Messages request ([`gate_messages`]).
#[derive(Debug, PartialEq)]
pub enum Gate {
    /// No audio, or the model takes it: the body goes on unchanged (the Codex
    /// translator checks each clip's format and size).
    Pass,
    /// Every clip was replaced by [`placeholder`] text: send this body.
    Rewritten(Value),
    /// A 400 with this detail.
    Refuse(String),
}

/// Fast pre-check on the raw body: without `audio"` (the end of the
/// `"audio"` and `"input_audio"` type tags) there is no clip to gate.
pub fn may_carry_audio(body: &[u8]) -> bool {
    body.windows(6).any(|w| w == b"audio\"")
}

fn is_audio_block(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("audio")
}

fn message_has_audio(message: &Value) -> bool {
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| blocks.iter().any(is_audio_block))
}

/// Decide a Messages body against the model that will serve it.
///
/// - `takes_audio`: the clips go on ([`Gate::Pass`]).
/// - Otherwise, a clip in the LAST message is the turn's own input: refused,
///   unless `helper` (a harness request — title, status, a rerouted tier
///   request — never fails the user's turn over audio it did not need).
/// - A clip only in earlier messages is history (the session switched from an
///   audio model): it becomes placeholder text so the conversation goes on.
pub fn gate_messages(body: &Value, model: &str, takes_audio: bool, helper: bool) -> Gate {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Gate::Pass;
    };
    if takes_audio || !messages.iter().any(message_has_audio) {
        return Gate::Pass;
    }
    if !helper && messages.last().is_some_and(message_has_audio) {
        return Gate::Refuse(refusal(model));
    }
    Gate::Rewritten(strip_audio(body, model))
}

/// `body` with every audio block in `messages` replaced by placeholder text.
pub fn strip_audio(body: &Value, model: &str) -> Value {
    let mut body = body.clone();
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                for block in blocks.iter_mut().filter(|b| is_audio_block(b)) {
                    *block = json!({"type": "text", "text": placeholder(model)});
                }
            }
        }
    }
    body
}

/// Check every `input_audio` part of a Responses request and canonicalize its
/// MIME type in place. Refused when the model takes no audio, for a `file_id`
/// clip (llmux does not proxy the file upload), or for a bad clip.
pub fn gate_responses(input: &mut Value, model: &str, takes_audio: bool) -> Result<(), String> {
    let Some(items) = input.get_mut("input").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for (item_index, item) in items.iter_mut().enumerate() {
        let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for (part_index, part) in parts.iter_mut().enumerate() {
            if part.get("type").and_then(Value::as_str) != Some("input_audio") {
                continue;
            }
            let path = format!("input[{item_index}].content[{part_index}]");
            if !takes_audio {
                return Err(format!("{path}: {}", refusal(model)));
            }
            let Some(url) = part.get("audio_url").and_then(Value::as_str) else {
                return Err(format!(
                    "{path}: input_audio needs an `audio_url` base64 data URL (file_id audio is not supported)"
                ));
            };
            let (media_type, data) = url
                .strip_prefix("data:")
                .and_then(|rest| rest.split_once(";base64,"))
                .ok_or_else(|| format!("{path}.audio_url: expected a base64 data URL"))?;
            let canonical = check_clip(media_type, data).map_err(|e| format!("{path}: {e}"))?;
            if canonical != media_type {
                let url = data_url(canonical, data);
                part["audio_url"] = json!(url);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn audio_block() -> Value {
        json!({"type": "audio", "source": {"type": "base64", "media_type": "audio/wav", "data": b64(b"RIFF")}})
    }

    #[test]
    fn codex_mime_table_canonicalizes_and_refuses_the_rest() {
        for (given, canonical) in [
            ("audio/wav", "audio/wav"),
            ("audio/x-wav", "audio/wav"),
            ("audio/wave", "audio/wav"),
            ("audio/vnd.wave", "audio/wav"),
            ("audio/mpeg", "audio/mpeg"),
            ("audio/mp3", "audio/mpeg"),
            ("audio/mp4", "audio/mp4"),
            ("audio/m4a", "audio/mp4"),
            ("audio/x-m4a", "audio/mp4"),
            ("audio/webm", "audio/webm"),
            ("audio/ogg", "audio/ogg"),
            ("Audio/OGG; codecs=opus", "audio/ogg"),
        ] {
            assert_eq!(canonical_media_type(given), Some(canonical), "{given}");
        }
        for refused in ["audio/flac", "audio/aac", "audio/x-ms-wma", "video/mp4", ""] {
            assert_eq!(canonical_media_type(refused), None, "{refused}");
        }
    }

    #[test]
    fn check_clip_names_format_size_and_base64() {
        assert_eq!(check_clip("audio/x-wav", &b64(b"RIFF")), Ok("audio/wav"));
        let flac = check_clip("audio/flac", &b64(b"fLaC")).unwrap_err();
        assert!(
            flac.contains("audio/flac") && flac.contains(ACCEPTED_FORMATS),
            "{flac}"
        );
        let bad = check_clip("audio/wav", "not base64!").unwrap_err();
        assert!(bad.contains("not valid base64"), "{bad}");
        assert!(!bad.contains("not base64!"), "payload leaked: {bad}");
        assert!(check_clip("audio/wav", "").unwrap_err().contains("empty"));
        // One base64 quantum past 50 MiB is refused before decoding.
        let over = "A".repeat((MAX_AUDIO_BYTES / 3 + 2) * 4);
        assert!(check_clip("audio/wav", &over)
            .unwrap_err()
            .contains("50 MiB"));
        // Exactly 50 MiB passes.
        let at = b64(&vec![0u8; MAX_AUDIO_BYTES]);
        assert_eq!(check_clip("audio/wav", &at), Ok("audio/wav"));
    }

    #[test]
    fn audio_model_passes_every_clip() {
        let body = json!({"messages": [{"role": "user", "content": [audio_block()]}]});
        assert_eq!(
            gate_messages(&body, "gpt-6.3-astra", true, false),
            Gate::Pass
        );
    }

    #[test]
    fn no_audio_passes_untouched() {
        let body = json!({"messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(
            gate_messages(&body, "claude-opus-5-5", false, false),
            Gate::Pass
        );
    }

    #[test]
    fn new_audio_to_a_model_without_audio_is_refused() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "what does it say?"}, audio_block()
        ]}]});
        let Gate::Refuse(detail) = gate_messages(&body, "claude-opus-5-5", false, false) else {
            panic!("expected a refusal");
        };
        assert!(
            detail.contains("`claude-opus-5-5` does not take audio input"),
            "{detail}"
        );
    }

    #[test]
    fn audio_in_history_becomes_placeholder_text() {
        let body = json!({"messages": [
            {"role": "user", "content": [audio_block()]},
            {"role": "assistant", "content": "It says pineapple."},
            {"role": "user", "content": "and now?"},
        ]});
        let Gate::Rewritten(out) = gate_messages(&body, "claude-opus-5-5", false, false) else {
            panic!("expected a rewrite");
        };
        assert_eq!(
            out["messages"][0]["content"][0],
            json!({"type": "text", "text": placeholder("claude-opus-5-5")})
        );
        assert_eq!(out["messages"][2], body["messages"][2]);
    }

    #[test]
    fn helper_requests_get_placeholder_instead_of_refusal() {
        let body = json!({"messages": [{"role": "user", "content": [audio_block()]}]});
        let Gate::Rewritten(out) = gate_messages(&body, "gpt-6-luna", false, true) else {
            panic!("expected a rewrite");
        };
        assert!(!out.to_string().contains("\"audio\""));
    }

    #[test]
    fn raw_precheck_finds_the_audio_type() {
        assert!(may_carry_audio(br#"{"type":"audio"}"#));
        assert!(may_carry_audio(br#"{"type":"input_audio"}"#));
        assert!(!may_carry_audio(br#"{"type":"image"}"#));
    }

    #[test]
    fn responses_audio_is_checked_and_canonicalized() {
        let mut input = json!({"input": [{"type": "message", "role": "user", "content": [
            {"type": "input_audio", "audio_url": format!("data:audio/x-wav;base64,{}", b64(b"RIFF"))}
        ]}]});
        gate_responses(&mut input, "gpt-6.3-astra", true).unwrap();
        assert!(input["input"][0]["content"][0]["audio_url"]
            .as_str()
            .unwrap()
            .starts_with("data:audio/wav;base64,"));

        let refused = gate_responses(&mut input, "gpt-6.2-sol", false).unwrap_err();
        assert!(
            refused.contains("`gpt-6.2-sol` does not take audio input"),
            "{refused}"
        );

        let mut file = json!({"input": [{"type": "message", "role": "user", "content": [
            {"type": "input_audio", "file_id": "file_1"}
        ]}]});
        assert!(gate_responses(&mut file, "gpt-6.3-astra", true)
            .unwrap_err()
            .contains("file_id"));

        let mut flac = json!({"input": [{"type": "message", "role": "user", "content": [
            {"type": "input_audio", "audio_url": format!("data:audio/flac;base64,{}", b64(b"fLaC"))}
        ]}]});
        assert!(gate_responses(&mut flac, "gpt-6.3-astra", true)
            .unwrap_err()
            .contains(ACCEPTED_FORMATS));
    }
}
