//! Audio input (`.prd/29-audio-input.md`): the formats and limits Codex
//! applies, and the gate that lets audio reach only a model that takes it.
//!
//! Source: openai/codex `codex-rs/utils/audio` and `codex-rs/protocol`
//! (main, read 2026-12-15) and `models.json` @ 219674a394f6 (2026-12-11),
//! where `gpt-6.3-astra` is the one model whose `input_modalities` list
//! `audio`. Which models those are is [`crate::catalog::takes_audio`].
//! Codex also caps a recording at 20 minutes (`MAX_AUDIO_SECONDS`); llmux does
//! not decode audio to measure it — the client measures (soma-work does) and
//! the upstream refuses a longer clip with its own error.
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

/// Check one base64 clip and return its canonical MIME type. The decoded
/// size is computed exactly from the encoded length and its padding, so an
/// oversized clip is refused without being decoded; the base64 is then checked
/// in fixed-size chunks, so a clip never allocates its decoded size. The
/// payload never enters an error message.
pub fn check_clip(media_type: &str, data: &str) -> Result<&'static str, String> {
    let canonical = canonical_media_type(media_type).ok_or_else(|| {
        format!(
            "unsupported audio format `{}`; use {ACCEPTED_FORMATS}",
            shown(media_type)
        )
    })?;
    if data.is_empty() {
        return Err("audio data is empty".to_string());
    }
    let invalid = || "audio data is not valid base64".to_string();
    if !data.len().is_multiple_of(4) {
        return Err(invalid());
    }
    let padding = data.bytes().rev().take(2).filter(|b| *b == b'=').count();
    if data.len() / 4 * 3 - padding > MAX_AUDIO_BYTES {
        return Err(over_limit());
    }
    // Padding only at the very end; then every 4 KiB chunk (whole quanta)
    // decodes on its own into one reused buffer.
    if data.as_bytes()[..data.len() - padding].contains(&b'=') {
        return Err(invalid());
    }
    let mut buffer = [0u8; 3 * 1024];
    for chunk in data.as_bytes().chunks(4 * 1024) {
        base64::engine::general_purpose::STANDARD
            .decode_slice(chunk, &mut buffer)
            .map_err(|_| invalid())?;
    }
    Ok(canonical)
}

/// A client-supplied label as an error shows it: at most 64 characters.
fn shown(label: &str) -> String {
    let mut out: String = label.chars().take(64).collect();
    if out.len() < label.len() {
        out.push('…');
    }
    out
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

/// Why a model gets no audio, as the client reads it (the client-supplied
/// model name shortened to 64 characters).
pub fn refusal(model: &str) -> String {
    format!(
        "model `{}` does not take audio input; send audio only to a model whose \
         input_modalities include \"audio\" (gpt-6.3-astra)",
        shown(model)
    )
}

/// The text that stands in for a clip a model cannot take. Fixed: it names
/// no client-supplied value, so replacing many clips cannot grow the body.
pub const PLACEHOLDER: &str = "[audio clip omitted: this model does not take audio input]";

/// Cheap, sound pre-check on the raw body. A JSON string that spells
/// `audio` (the `"audio"` and `"input_audio"` type tags) without escapes ends
/// in the bytes `audio"`; with escapes it needs a `\u` (no other JSON escape
/// stands for a letter). A body with neither carries no audio tag.
pub fn may_carry_audio(body: &[u8]) -> bool {
    body.windows(6).any(|w| w == b"audio\"") || body.windows(2).any(|w| w == b"\\u")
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

/// Decide a Messages body against the model that will serve it, in place.
/// `Ok(true)` = clips were replaced by [`PLACEHOLDER`] text (send the
/// rewritten body), `Ok(false)` = unchanged, `Err` = a 400 with this detail.
///
/// - A clip on a message that is not the user's is refused.
/// - Otherwise, a clip in the current turn — every message after the last
///   `assistant` message — is the turn's own input: refused, unless `helper`
///   (a harness request — title, status, a rerouted tier request — never fails
///   the user's turn over audio it did not need).
/// - A clip only in earlier turns is history (the session switched away from
///   an audio model): placeholder text, so the conversation goes on.
///
/// Only for a model without audio: an audio model's clips are checked by the
/// Codex translator (format, size, user role).
pub fn gate_messages(body: &mut Value, model: &str, helper: bool) -> Result<bool, String> {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Ok(false);
    };
    if let Some(index) = messages
        .iter()
        .position(|m| m.get("role").and_then(Value::as_str) != Some("user") && message_has_audio(m))
    {
        return Err(format!(
            "messages[{index}]: audio blocks are only supported on `user` messages"
        ));
    }
    // A trailing assistant message is a prefill of the reply, not a finished
    // turn: the current turn ends at the last user message.
    let end = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map_or(0, |i| i + 1);
    let current = messages[..end]
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .map_or(0, |i| i + 1);
    if !helper && messages[current..end].iter().any(message_has_audio) {
        return Err(refusal(model));
    }
    Ok(strip_audio(body))
}

/// Replace every audio block in `messages` by [`PLACEHOLDER`] text, in place
/// (the clip's payload is dropped, never copied). Whether anything was
/// replaced.
pub fn strip_audio(body: &mut Value) -> bool {
    let mut replaced = false;
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                for block in blocks.iter_mut().filter(|b| is_audio_block(b)) {
                    *block = json!({"type": "text", "text": PLACEHOLDER});
                    replaced = true;
                }
            }
        }
    }
    replaced
}

/// An `input` item the model or the server produced (its message, reasoning,
/// a tool call, a compaction, an MCP listing or approval request): what comes
/// after the last one is the current turn.
fn is_model_output(item: &Value) -> bool {
    item.get("role").and_then(Value::as_str) == Some("assistant")
        || item.get("type").and_then(Value::as_str).is_some_and(|t| {
            matches!(
                t,
                "reasoning"
                    | "compaction"
                    | "compaction_summary"
                    | "mcp_list_tools"
                    | "mcp_approval_request"
            ) || t.ends_with("_call")
        })
}

fn is_input_audio(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("input_audio")
}

/// Gate every `input_audio` part of a Responses request, in place, by the
/// same rule as [`gate_messages`]: for a model without audio a clip in the
/// current turn is refused and an earlier one becomes `input_text`
/// placeholder; for an audio model each clip must sit on a `user` item, carry
/// an `audio_url` base64 data URL and no `file_id` (llmux does not proxy the
/// file upload), and pass [`check_clip`] — its MIME type is canonicalized.
pub fn gate_responses(input: &mut Value, model: &str, takes_audio: bool) -> Result<(), String> {
    let Some(items) = input.get_mut("input").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    // A clip off a user item is refused before anything is rewritten, for
    // any model: history replacement never hides a malformed request.
    for (item_index, item) in items.iter().enumerate() {
        let user = item.get("role").and_then(Value::as_str) == Some("user");
        let parts = item.get("content").and_then(Value::as_array);
        if let Some(part_index) = parts.and_then(|p| p.iter().position(is_input_audio)) {
            if !user {
                return Err(format!(
                    "input[{item_index}].content[{part_index}]: input_audio is only supported on `user` items"
                ));
            }
        }
    }
    let current = items.iter().rposition(is_model_output).map_or(0, |i| i + 1);
    for (item_index, item) in items.iter_mut().enumerate() {
        let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for (part_index, part) in parts.iter_mut().enumerate() {
            if !is_input_audio(part) {
                continue;
            }
            let path = format!("input[{item_index}].content[{part_index}]");
            if !takes_audio {
                if item_index >= current {
                    return Err(format!("{path}: {}", refusal(model)));
                }
                *part = json!({"type": "input_text", "text": PLACEHOLDER});
                continue;
            }
            if part.get("file_id").is_some() {
                return Err(format!(
                    "{path}: file_id audio is not supported; send an `audio_url` base64 data URL"
                ));
            }
            let Some(url) = part.get("audio_url").and_then(Value::as_str) else {
                return Err(format!(
                    "{path}: input_audio needs an `audio_url` base64 data URL"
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
        let bad = check_clip("audio/wav", "not base64!!").unwrap_err();
        assert!(bad.contains("not valid base64"), "{bad}");
        assert!(!bad.contains("base64!!"), "payload leaked: {bad}");
        assert!(check_clip("audio/wav", "UklGR")
            .unwrap_err()
            .contains("not valid base64"));
        assert!(check_clip("audio/wav", "").unwrap_err().contains("empty"));
    }

    /// The size is exact before decoding: one byte over is refused (an
    /// invalid payload proves nothing was decoded), exactly 50 MiB passes.
    #[test]
    fn check_clip_size_is_exact_before_decoding() {
        // 50 MiB + 1 byte is exactly 17,476,267 unpadded quanta. `!` is not
        // base64: a size refusal proves the payload was never decoded.
        assert!((MAX_AUDIO_BYTES + 1).is_multiple_of(3));
        let over = "!".repeat((MAX_AUDIO_BYTES + 1) / 3 * 4);
        assert!(check_clip("audio/wav", &over)
            .unwrap_err()
            .contains("50 MiB"));
        let at = b64(&vec![0u8; MAX_AUDIO_BYTES]);
        assert_eq!(check_clip("audio/wav", &at), Ok("audio/wav"));
    }

    #[test]
    fn no_audio_passes_untouched() {
        let mut body = json!({"messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(
            gate_messages(&mut body, "claude-opus-5-5", false),
            Ok(false)
        );
    }

    #[test]
    fn new_audio_to_a_model_without_audio_is_refused() {
        let mut body = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "what does it say?"}, audio_block()
        ]}]});
        let detail = gate_messages(&mut body, "claude-opus-5-5", false).unwrap_err();
        assert!(
            detail.contains("`claude-opus-5-5` does not take audio input"),
            "{detail}"
        );
    }

    /// The current turn is every message after the last assistant message: a
    /// clip followed by another user message is still the turn's own input.
    #[test]
    fn audio_anywhere_in_the_current_turn_is_refused() {
        let mut body = json!({"messages": [
            {"role": "user", "content": "earlier"},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": [audio_block()]},
            {"role": "user", "content": "what does it say?"},
        ]});
        assert!(gate_messages(&mut body, "claude-opus-5-5", false).is_err());
    }

    #[test]
    fn audio_in_history_becomes_placeholder_text() {
        let mut body = json!({"messages": [
            {"role": "user", "content": [audio_block()]},
            {"role": "assistant", "content": "It says pineapple."},
            {"role": "user", "content": "and now?"},
        ]});
        let last = body["messages"][2].clone();
        assert_eq!(gate_messages(&mut body, "claude-opus-5-5", false), Ok(true));
        assert_eq!(
            body["messages"][0]["content"][0],
            json!({"type": "text", "text": PLACEHOLDER})
        );
        assert_eq!(body["messages"][2], last);
    }

    #[test]
    fn helper_requests_get_placeholder_instead_of_refusal() {
        let mut body = json!({"messages": [{"role": "user", "content": [audio_block()]}]});
        assert_eq!(gate_messages(&mut body, "gpt-6-luna", true), Ok(true));
        assert!(!body.to_string().contains("\"audio\""));
    }

    /// JSON escapes cannot hide a tag from the pre-check.
    #[test]
    fn raw_precheck_finds_the_audio_type_however_it_is_spelled() {
        assert!(may_carry_audio(br#"{"type":"audio"}"#));
        assert!(may_carry_audio(br#"{"type":"input_audio"}"#));
        assert!(may_carry_audio(br#"{"type":"au\u0064io"}"#));
        let escaped: Value = serde_json::from_slice(br#"{"type":"au\u0064io"}"#).unwrap();
        assert_eq!(escaped["type"], "audio");
        assert!(!may_carry_audio(br#"{"type":"image"}"#));
    }

    fn responses_clip(mime: &str) -> Value {
        json!({"type": "input_audio", "audio_url": format!("data:{mime};base64,{}", b64(b"RIFF"))})
    }

    #[test]
    fn responses_audio_is_checked_and_canonicalized() {
        let mut input = json!({"input": [{"type": "message", "role": "user", "content": [
            responses_clip("audio/x-wav")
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

        for part in [
            json!({"type": "input_audio", "file_id": "file_1"}),
            json!({"type": "input_audio", "file_id": "file_1",
                   "audio_url": format!("data:audio/wav;base64,{}", b64(b"RIFF"))}),
        ] {
            let mut file =
                json!({"input": [{"type": "message", "role": "user", "content": [part]}]});
            assert!(gate_responses(&mut file, "gpt-6.3-astra", true)
                .unwrap_err()
                .contains("file_id"));
        }

        let mut flac = json!({"input": [{"type": "message", "role": "user", "content": [
            responses_clip("audio/flac")
        ]}]});
        assert!(gate_responses(&mut flac, "gpt-6.3-astra", true)
            .unwrap_err()
            .contains(ACCEPTED_FORMATS));

        let mut developer = json!({"input": [{"type": "message", "role": "developer", "content": [
            responses_clip("audio/wav")
        ]}]});
        assert!(gate_responses(&mut developer, "gpt-6.3-astra", true)
            .unwrap_err()
            .contains("`user` items"));
    }

    /// A Codex session that switched away from astra replays its clip as
    /// history: placeholder, not a 400.
    #[test]
    fn responses_history_audio_becomes_placeholder() {
        let mut input = json!({"input": [
            {"type": "message", "role": "user", "content": [responses_clip("audio/wav")]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "pineapple"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "thanks"}]},
        ]});
        gate_responses(&mut input, "gpt-6.2-sol", false).unwrap();
        assert_eq!(
            input["input"][0]["content"][0],
            json!({"type": "input_text", "text": PLACEHOLDER})
        );
    }

    /// Chunked validation: padding only at the end, any chunk's bad byte
    /// refused, a long label shortened in the error.
    #[test]
    fn check_clip_validates_in_chunks_and_bounds_labels() {
        let long = b64(&vec![7u8; 10_000]);
        assert_eq!(check_clip("audio/wav", &long), Ok("audio/wav"));
        let mut bad = long.clone();
        bad.replace_range(5000..5001, "!");
        assert!(check_clip("audio/wav", &bad)
            .unwrap_err()
            .contains("not valid base64"));
        let mut early_pad = long.clone();
        early_pad.replace_range(100..104, "AA==");
        assert!(check_clip("audio/wav", &early_pad)
            .unwrap_err()
            .contains("not valid base64"));
        let label = format!("audio/{}", "x".repeat(10_000));
        let detail = check_clip(&label, "UklGRg==").unwrap_err();
        assert!(detail.len() < 200, "{}", detail.len());
        assert!(refusal(&"m".repeat(10_000)).len() < 300);
    }

    #[test]
    fn audio_on_a_non_user_message_is_refused() {
        let mut body = json!({"messages": [
            {"role": "assistant", "content": [audio_block()]},
            {"role": "user", "content": "hi"},
        ]});
        assert!(gate_messages(&mut body, "m", true)
            .unwrap_err()
            .contains("only supported on `user` messages"));
    }

    /// A tool loop: the current turn is the tool output after the model's
    /// call, so a clip before the call is history.
    #[test]
    fn responses_tool_only_turn_treats_earlier_audio_as_history() {
        let mut input = json!({"input": [
            {"type": "message", "role": "user", "content": [responses_clip("audio/wav")]},
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "ok"},
        ]});
        gate_responses(&mut input, "gpt-6.2-sol", false).unwrap();
        assert_eq!(input["input"][0]["content"][0]["text"], PLACEHOLDER);
    }

    /// A trailing assistant prefill does not end the turn: the clip before it
    /// is the turn's own input.
    #[test]
    fn audio_before_an_assistant_prefill_is_the_current_turn() {
        let mut body = json!({"messages": [
            {"role": "user", "content": [audio_block()]},
            {"role": "assistant", "content": "The clip says"},
        ]});
        assert!(gate_messages(&mut body, "claude-opus-5-5", false).is_err());
    }

    /// A compaction item is the server's output: a clip before it is history.
    #[test]
    fn responses_compaction_is_a_turn_boundary() {
        let mut input = json!({"input": [
            {"type": "message", "role": "user", "content": [responses_clip("audio/wav")]},
            {"type": "compaction", "encrypted_content": "opaque"},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go on"}]},
        ]});
        gate_responses(&mut input, "gpt-6.2-sol", false).unwrap();
        assert_eq!(input["input"][0]["content"][0]["text"], PLACEHOLDER);
    }

    /// The role check comes first: an assistant item's clip is refused even
    /// where history replacement would otherwise have hidden it.
    #[test]
    fn responses_non_user_audio_is_refused_before_history_rewrite() {
        let input = json!({"input": [
            {"type": "message", "role": "assistant", "content": [responses_clip("audio/wav")]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]},
        ]});
        for takes in [true, false] {
            assert!(gate_responses(&mut input.clone(), "m", takes)
                .unwrap_err()
                .contains("`user` items"));
        }
    }
}
