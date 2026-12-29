//! Anthropic Messages → OpenAI-Responses **request** translation with an
//! explicit compatibility contract (`docs/responses-compatibility/spec.md`).
//!
//! 1. **Convert what the endpoints actually accept.** Base64 images (top level
//!    and nested in a `tool_result`), every `tool_choice` variant, and — on
//!    grok — `max_tokens`. All are live-verified against the two OAuth
//!    backends llmux speaks to (receipts in the spec's §1). Images go
//!    upstream **byte-for-byte** in every format the flavor's gateway answered
//!    (see [`passthrough_media_types`]); llmux converts only where Anthropic
//!    accepts a format the gateway does not, which today is exactly GIF on
//!    grok ([`convert_to_png`]). Relabelling is not conversion — the pixels
//!    are really decoded and really re-encoded.
//! 2. **Never drop the rest silently.** Anything unsupported is a typed
//!    [`ProviderError::InvalidRequest`] naming the JSON path (HTTP 400 locally,
//!    no upstream call, no credential refresh). The only tolerated losses are
//!    the ones the wire makes unavoidable — a codex `max_tokens`, the `thinking`
//!    config, and `thinking` blocks without this backend's own ciphertext — and
//!    those are reported in a [`CompatibilityReport`] the proxy turns into
//!    response headers.
//!
//! Error strings carry the field PATH (`messages[2].content[1].source.data`)
//! and never the payload itself: a 20 MiB base64 blob must not land in a log.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Cursor, Write};

use base64::Engine;
use image::codecs::gif::GifDecoder;
use image::codecs::png::PngEncoder;
use image::{ImageDecoder, ImageEncoder, Limits};
use serde_json::{json, Map, Value};

use super::responses::RequestPlan;
use super::ProviderError;

/// Largest decoded image llmux forwards, per block — and, for a converted
/// GIF, the cap on the PNG that leaves here. Beyond this the request is
/// rejected locally rather than burning an upstream round trip on a payload
/// both backends refuse.
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// Largest pixel buffer llmux will allocate to convert ONE image.
///
/// The compressed-size cap above says nothing about this: a 99-byte GIF can
/// legally declare 65535×65535 in its logical screen descriptor, which is a
/// 16 GiB RGBA frame. 128 MiB is ~33 MP at RGBA — a 6016×3384 retina
/// screenshot (81 MiB) fits with room to spare, a decompression bomb does not.
///
/// This budget is the ONLY size limit on the conversion path, which is why the
/// headroom above is real rather than nominal. The `gif` backend does carry a
/// 50 MB per-frame default (`gif` 0.14.2 `reader/mod.rs:125`, checked against
/// `width × height × 4` since `image` asks for `ColorOutput::RGBA` in
/// `codecs/gif.rs:61`), and `image` 0.25.10 never calls `set_memory_limit` —
/// but that default is not on this path: `GifDecoder::read_image` writes into
/// the caller-owned slice below (`codecs/gif.rs:157-159` →
/// `gif` `reader/converter.rs:186-223`, whose signature takes no limit), and
/// the crate consults its limit only when it allocates the buffer itself
/// (`reader/decoder.rs:417-424`, the `OutputBuffer::Vec` variant). So nothing
/// under this number can be refused by a limit llmux did not choose, and a
/// size question never reaches the user as "not a decodable GIF image".
const MAX_DECODED_IMAGE_BYTES: u64 = 128 * 1024 * 1024;

/// Leading marker for a `tool_result` whose `is_error` is true. Responses has
/// no error flag on `function_call_output`, and presenting a failed tool result
/// as a successful one is a correctness bug (the model reports success it never
/// got), so the failure rides in the text — namespaced so it cannot be confused
/// with tool output.
const TOOL_RESULT_ERROR_MARKER: &str = "[llmux:tool-result-error]";

/// Which Responses backend the body is being built for. The translation is
/// shared; only the few places where the two endpoints provably differ branch
/// on this (see the spec's compatibility matrix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsesFlavor {
    /// `chatgpt.com/backend-api/codex/responses` (ChatGPT subscription).
    Codex,
    /// `cli-chat-proxy.grok.com/v1/responses` (Grok subscription).
    Grok,
}

impl ResponsesFlavor {
    /// Lowercase name, as the compatibility spec and the refusal messages
    /// spell it (`Debug` would shout `Codex` at a user reading a 400).
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Grok => "grok",
        }
    }
}

/// Claude Code echoes extra fields on text blocks, not on the parent message.
pub(crate) const PHASE_FIELD: &str = "llmux_phase";

pub(crate) fn known_phase(phase: &str) -> bool {
    matches!(phase, "commentary" | "partial_answer" | "final_answer")
}

pub(crate) fn replay_phase(block: &Value, flavor: ResponsesFlavor) -> Option<&str> {
    let (source, phase) = block.get(PHASE_FIELD)?.as_str()?.split_once(':')?;
    (source == flavor.label() && known_phase(phase)).then_some(phase)
}

/// Prefix of the `signature` llmux puts on a `thinking` block that carries a
/// Responses backend's own reasoning (spec §R4). The full form is
/// `llmux-rs1:<flavor>:<encrypted_content>`: the backend's opaque reasoning
/// ciphertext, labelled with the backend that minted it.
///
/// It is NOT an Anthropic signature. The native Messages paths strip any
/// thinking block carrying it ([`super::anthropic::strip_foreign_thinking`])
/// so a `/model` switch back to Claude never sends it to api.anthropic.com.
pub(crate) const REASONING_SIGNATURE_PREFIX: &str = "llmux-rs1:";

/// The `thinking.signature` that carries `encrypted_content` from `flavor`.
pub(crate) fn reasoning_signature(flavor: ResponsesFlavor, encrypted_content: &str) -> String {
    format!(
        "{REASONING_SIGNATURE_PREFIX}{}:{encrypted_content}",
        flavor.label()
    )
}

/// Is `signature` one llmux minted with [`reasoning_signature`] (for any
/// flavor)?
pub(crate) fn is_reasoning_signature(signature: &str) -> bool {
    signature.starts_with(REASONING_SIGNATURE_PREFIX)
}

/// The `encrypted_content` of a `thinking` block that was minted for `flavor`;
/// `None` for any other block and any other signature, including another
/// flavor's (one backend cannot read the other's ciphertext).
pub(crate) fn replayable_reasoning(block: &Value, flavor: ResponsesFlavor) -> Option<&str> {
    if block["type"] != "thinking" {
        return None;
    }
    let signature = block["signature"].as_str()?;
    signature
        .strip_prefix(REASONING_SIGNATURE_PREFIX)?
        .strip_prefix(flavor.label())?
        .strip_prefix(':')
        .filter(|encrypted| !encrypted.is_empty())
}

/// Media types `flavor`'s gateway takes as-is, in the order a refusal message
/// lists them.
///
/// These are the formats llmux does **not** decode at all — an untrusted
/// payload it never has to parse is one it cannot be broken by — so the
/// client's exact base64 is what goes on the wire.
///
/// Live probes 2026-09-17 (receipts in the spec's §R1a): codex answered
/// 200 to png, jpeg, webp AND gif; grok answered 200 to png, jpeg and webp and
/// refused gif with `400 {"code":"invalid_image", … "Downloaded response does
/// not contain a valid JPG, PNG, WebP, or ICO image."}`. Anthropic's Messages
/// API accepts exactly jpeg/png/gif/webp, so this covers every image a client
/// can legally send.
fn passthrough_media_types(flavor: ResponsesFlavor) -> &'static [&'static str] {
    match flavor {
        ResponsesFlavor::Codex => &["image/png", "image/jpeg", "image/webp", "image/gif"],
        ResponsesFlavor::Grok => &["image/png", "image/jpeg", "image/webp"],
    }
}

/// Media types Anthropic accepts that `flavor`'s gateway does NOT, and that
/// llmux therefore re-encodes as PNG instead of handing the user a 400 to fix
/// by hand. Every entry needs a matching arm in [`convert_to_png`].
fn converted_media_types(flavor: ResponsesFlavor) -> &'static [&'static str] {
    match flavor {
        // Codex takes all four Anthropic formats verbatim: nothing to convert.
        ResponsesFlavor::Codex => &[],
        // Grok's `invalid_image` refusal above names JPG/PNG/WebP/ICO, so a
        // GIF's pixels travel as PNG.
        ResponsesFlavor::Grok => &["image/gif"],
    }
}

/// The accepted set as a refusal message names it: short form, this flavor's
/// own list, byte-for-byte types first (`png, jpeg, webp, gif`).
fn accepted_image_media_types(flavor: ResponsesFlavor) -> String {
    passthrough_media_types(flavor)
        .iter()
        .chain(converted_media_types(flavor))
        .map(|media_type| media_type.trim_start_matches("image/"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What this request loses on the way upstream. Empty = fully faithful.
///
/// `omitted_fields` names the request fields that are NOT forwarded;
/// `warnings` is the superset the proxy reports: every omitted field plus
/// semantic caveats that omit nothing (`max_tokens_semantics` on grok,
/// `web_search.blocked_domains` on codex, `system_message_as_user` on gemini).
/// Both are sorted and deduped so the header value is stable across requests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompatibilityReport {
    pub omitted_fields: Vec<&'static str>,
    pub warnings: Vec<&'static str>,
}

impl CompatibilityReport {
    /// No loss and no caveat — the request goes upstream faithfully.
    pub fn is_empty(&self) -> bool {
        self.omitted_fields.is_empty() && self.warnings.is_empty()
    }

    /// Record a field that is dropped: it is both an omission and a warning.
    pub(crate) fn omit(&mut self, field: &'static str) {
        self.omitted_fields.push(field);
        self.warnings.push(field);
    }

    /// Record a caveat that omits nothing (the value IS forwarded, its meaning
    /// upstream is not provably identical).
    pub(crate) fn warn(&mut self, warning: &'static str) {
        self.warnings.push(warning);
    }

    /// Sort + dedup both lists so the header value is stable.
    pub(crate) fn finish(mut self) -> Self {
        self.omitted_fields.sort_unstable();
        self.omitted_fields.dedup();
        self.warnings.sort_unstable();
        self.warnings.dedup();
        self
    }
}

/// Validate an Anthropic Messages body against what `flavor` can express and
/// report the residual loss. Returns `Err` for anything that would otherwise be
/// silently dropped — the proxy answers 400 with the message, before any
/// upstream call or credential refresh.
///
/// `count_tokens` switches to the `/v1/messages/count_tokens` contract: images
/// are rejected (no honest token estimate exists for them) and the
/// inference-only `max_tokens` caveats are skipped, since counting sends no
/// output budget anywhere.
///
/// Runs the SAME conversion [`build_responses_body`] runs, so a body that
/// validates here cannot fail there and vice versa.
pub fn validate_request(
    body: &Value,
    flavor: ResponsesFlavor,
    count_tokens: bool,
) -> Result<CompatibilityReport, ProviderError> {
    Ok(convert(body, flavor, count_tokens)?.report)
}

/// Translate an Anthropic Messages body into a Responses API body under
/// `plan` + `flavor`. Returns `(upstream_body, client_requested_stream)`;
/// upstream is always `stream: true` (non-stream clients get the aggregated
/// result).
///
/// Validation is not optional: this calls [`validate_request`]'s conversion
/// itself, so a caller that skips validation still cannot ship a body with
/// silently-dropped content.
pub fn build_responses_body(
    body: &Value,
    plan: &RequestPlan<'_>,
    flavor: ResponsesFlavor,
) -> Result<(Value, bool), ProviderError> {
    let client_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let converted = convert(body, flavor, false)?;
    let prompt = converted.prompt;
    // Backstop to the entry gate: audio reaches only a model that takes it,
    // judged on the model actually sent upstream.
    if has_input_audio(&prompt.input) && !crate::catalog::takes_audio(plan.upstream_model) {
        return Err(invalid(
            "messages",
            &crate::audio::refusal(plan.upstream_model),
        ));
    }

    let mut include = vec!["reasoning.encrypted_content"];
    if flavor == ResponsesFlavor::Codex && prompt.tools.iter().flatten().any(is_hosted_search) {
        // The pages that a search found. xAI lists them unasked.
        include.push("web_search_call.action.sources");
    }
    let mut upstream = json!({
        "model": plan.upstream_model,
        "instructions": prompt.instructions,
        "input": prompt.input,
        "store": false,
        "stream": true,
        "include": include,
    });
    if let Some(format) = prompt.output_format {
        upstream["text"] = json!({"format": format});
    }
    // Tools travel as a trio. With no tools, `tool_choice` is vacuous
    // (`auto`/`none` mean the same thing) and `parallel_tool_calls` has nothing
    // to parallelize, while xAI is documented to REJECT a `tool_choice` without
    // tools — so all three are omitted together on both flavors.
    if let Some(tools) = prompt.tools {
        upstream["tools"] = json!(tools);
        upstream["parallel_tool_calls"] = json!(converted.parallel_tool_calls.unwrap_or(true));
        if let Some(choice) = converted.tool_choice {
            upstream["tool_choice"] = choice;
        }
    }
    // `max_output_tokens` is only ever set for grok (codex 400s on it); the
    // flavor decision happened in `convert`.
    if let Some(max_output_tokens) = converted.max_output_tokens {
        upstream["max_output_tokens"] = json!(max_output_tokens);
    }
    // Reasoning effort: omit to keep the backend default (`None` plan value).
    if let Some(effort) = plan.effort.as_deref() {
        upstream["reasoning"] = json!({ "effort": effort });
    }
    // Fast mode: codex stores "fast" in config but sends `service_tier:
    // "priority"` on the wire. Only emit the field when the plan asks.
    if plan.priority_tier {
        upstream["service_tier"] = json!("priority");
    }
    upstream["prompt_cache_key"] = json!(super::responses::prefix_cache_key(&upstream));
    Ok((upstream, client_stream))
}

/// Everything the conversion produces: the upstream body parts plus the
/// residual-loss report. Kept separate from the JSON assembly so
/// [`validate_request`] can run the identical checks without building a body.
struct Converted {
    prompt: Prompt,
    tool_choice: Option<Value>,
    parallel_tool_calls: Option<bool>,
    max_output_tokens: Option<u64>,
    report: CompatibilityReport,
}

/// Shared by upstream assembly and text-only preflight. Never count transport
/// metadata or generation budgets as part of the prompt.
pub(crate) struct Prompt {
    flavor: ResponsesFlavor,
    input: Vec<Value>,
    instructions: String,
    tools: Option<Vec<Value>>,
    output_format: Option<Value>,
}

pub(crate) fn prepare_count(
    body: &Value,
    flavor: ResponsesFlavor,
) -> Result<(CompatibilityReport, Prompt), ProviderError> {
    let converted = convert(body, flavor, true)?;
    Ok((converted.report, converted.prompt))
}

impl Prompt {
    /// Reference BPE plus a Codex framing estimate. The allowances below come
    /// from recorded item attribution, not a gateway contract (counting trace §3).
    pub(crate) fn estimate(self) -> u64 {
        let encoder = bpe_openai::o200k_base();
        let count = |s: &str| encoder.count(s) as u64;
        let text = |value: &Value| value.as_str().map_or(0, count);
        let codex = self.flavor == ResponsesFlavor::Codex;
        let codex_tool = |tool: &Value| {
            let named = text(&tool["name"]) + text(&tool["description"]);
            7 + named + count(&tool["parameters"].to_string())
        };
        let mut total = count(&self.instructions);
        if codex && !self.instructions.is_empty() {
            total += 4;
        }
        for item in &self.input {
            match item["type"].as_str() {
                Some("message") => {
                    total += text(&item["role"]) + if codex { 3 } else { 0 };
                    if let Some(parts) = item["content"].as_array() {
                        for part in parts {
                            total += text(&part["text"]);
                        }
                    }
                }
                // The Codex recordings assign the same cost to calls with
                // different random IDs. The IDs still go upstream unmodified.
                Some("function_call") => {
                    total += text(&item["name"]) + text(&item["arguments"]);
                    total += if codex { 14 } else { text(&item["call_id"]) };
                }
                Some("function_call_output") => {
                    total += text(&item["output"]);
                    total += if codex { 9 } else { text(&item["call_id"]) };
                }
                Some("additional_tools") => {
                    let tools = item["tools"].as_array();
                    total += tools.into_iter().flatten().map(codex_tool).sum::<u64>();
                }
                // Opaque reasoning is not text. Count-mode conversion rejects media.
                _ => {}
            }
        }
        if let Some(tools) = self.tools {
            if codex {
                total += tools.iter().map(codex_tool).sum::<u64>();
            } else {
                total += count(&Value::Array(tools).to_string());
            }
        }
        if let Some(format) = &self.output_format {
            total += count(&format.to_string());
        }
        if codex && total > 0 {
            total += 2; // Prime the response only for a nonempty prompt.
        }
        total.max(1)
    }
}

fn invalid(path: &str, message: &str) -> ProviderError {
    ProviderError::InvalidRequest(format!("{path}: {message}"))
}

fn convert(
    body: &Value,
    flavor: ResponsesFlavor,
    count_tokens: bool,
) -> Result<Converted, ProviderError> {
    if !body.is_object() {
        return Err(invalid("request body", "expected a JSON object"));
    }
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("messages", "expected an array"))?;

    let mut report = CompatibilityReport::default();
    let mut tools = match body.get("tools") {
        None | Some(Value::Null) => Tools::default(),
        Some(value) => convert_tools(value, flavor, &mut report)?,
    };
    let mut input: Vec<Value> = Vec::new();
    // Two channels, never mixed (spec §R8):
    // - top-level `system` → `instructions`, the same bytes on every turn of
    //   a conversation;
    // - a mid-conversation `messages[].role:"system"` (Claude Code's operator
    //   channel: environment and skill listings, nested CLAUDE.md, task
    //   notifications, reminders) → a `developer` input item AT ITS POSITION.
    // Folding the second into `instructions` lifted time-bound notes to the
    // top and rewrote the cached prefix whenever one arrived.
    for (index, message) in messages.iter().enumerate() {
        convert_message(
            index,
            message,
            flavor,
            count_tokens,
            &mut tools,
            &mut input,
            &mut report,
        )?;
    }
    let instructions = build_instructions(body.get("system"))?;

    let mut tool_choice = None;
    let mut parallel_tool_calls = None;
    if let Some(choice) = body.get("tool_choice").filter(|v| !v.is_null()) {
        let (choice, parallel) = convert_tool_choice(choice, &mut tools, &mut input)?;
        tool_choice = choice;
        parallel_tool_calls = parallel;
    }
    let tools = tools.ready;
    let tools = if tools.is_empty() {
        // Validation above still ran (a named choice with no tools is an
        // error, not a silent drop); what is dropped here is only vacuous.
        tool_choice = None;
        parallel_tool_calls = None;
        None
    } else {
        Some(tools)
    };

    let mut max_output_tokens = None;
    // ABSENT is legal (the no-cap body the codex idle probe and count_tokens
    // send); anything PRESENT — `null` included — must be a positive integer,
    // so an explicit limit is never quietly treated as "no limit asked".
    if let Some(value) = body.get("max_tokens") {
        let max = value
            .as_u64()
            .filter(|max| *max > 0)
            .ok_or_else(|| invalid("max_tokens", "expected a positive integer"))?;
        // Counting sends no output budget anywhere, so neither the omission
        // nor the semantics caveat applies to a count request.
        if !count_tokens {
            match flavor {
                // Live receipt: the codex OAuth backend answers
                // `400 Unsupported parameter: max_output_tokens` (probes
                // 2026-09-11 and 2026-09-14, cap 16 and cap 1). A search for a
                // substitute found no supported alternative cap parameter for
                // this backend — an absence of evidence over the fields looked
                // at, NOT proof that none exists; if one is ever verified, the
                // cap becomes forwardable here. Until then the cap is omitted
                // and REPORTED: llmux will neither send a field the backend
                // refuses nor fake enforcement by truncating locally.
                ResponsesFlavor::Codex => report.omit("max_tokens"),
                // Grok accepts the cap (live receipt: cap 16 → `incomplete` /
                // `max_output_tokens`). It is NOT provably the same budget:
                // the same capture REPORTED 302 output tokens, 286 of them
                // reasoning, so what the cap bounds is not the number the
                // client thinks it bounded. (What is billed for those tokens
                // is a separate question this receipt does not answer.)
                ResponsesFlavor::Grok => {
                    max_output_tokens = Some(max);
                    report.warn("max_tokens_semantics");
                }
            }
        }
    }

    // Generation controls outside the verified mapping. Neither subscription
    // endpoint's acceptance is verified (the public vendor APIs are not these
    // endpoints), so llmux refuses rather than forwarding on a public-API
    // assumption — and refuses rather than running at the backend default while
    // the client believes it set a temperature or a stop sequence.
    for field in ["temperature", "top_p", "top_k"] {
        if body.get(field).is_some_and(|value| !value.is_null()) {
            return Err(invalid(
                field,
                "sampling controls are not forwarded to the Responses backends \
                 (acceptance unverified); omit it to use the backend default",
            ));
        }
    }
    match body.get("stop_sequences") {
        // Absent, null, or an EMPTY array asks for nothing.
        None | Some(Value::Null) => {}
        Some(Value::Array(sequences)) if sequences.is_empty() => {}
        Some(Value::Array(_)) => {
            return Err(invalid(
                "stop_sequences",
                "stop sequences are not forwarded to the Responses backends \
                 (acceptance unverified); llmux will not emulate them locally",
            ))
        }
        Some(_) => return Err(invalid("stop_sequences", "expected an array of strings")),
    }
    // Top-level `thinking` is a CONFIG, not the private history blocks handled
    // per message — hence its own report name. It is validated and reported,
    // never translated: mapping a `budget_tokens` onto a reasoning effort would
    // invent a correspondence neither backend documents, and `disabled` cannot
    // be honored at all (grok-4.6 documents that reasoning cannot be turned
    // off). The proxy's activity log reads it for a label; the wire never does.
    if let Some(thinking) = body.get("thinking").filter(|value| !value.is_null()) {
        validate_thinking_config(thinking)?;
        // Counting sends no generation control upstream, so nothing is lost
        // there — but a malformed config is still worth telling the client.
        if !count_tokens {
            report.omit("thinking_config");
        }
    }

    Ok(Converted {
        prompt: Prompt {
            flavor,
            input,
            instructions,
            tools,
            output_format: output_format(body)?,
        },
        tool_choice,
        parallel_tool_calls,
        max_output_tokens,
        report: report.finish(),
    })
}

fn flag(value: &Value, path: &str, field: &str, default: bool) -> Result<bool, ProviderError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(set)) => Ok(*set),
        Some(_) => Err(invalid(&format!("{path}.{field}"), "expected a boolean")),
    }
}

/// Forward the schema verbatim: making an optional property required to fit
/// a gateway's strict subset would silently change the caller's contract.
fn output_format(body: &Value) -> Result<Option<Value>, ProviderError> {
    let Some(format) = body
        .pointer("/output_config/format")
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    if format["type"] != "json_schema" {
        return Err(invalid("output_config.format", "expected json_schema"));
    }
    if !format["schema"].is_object() {
        return Err(invalid(
            "output_config.format.schema",
            "expected a JSON Schema object",
        ));
    }
    let name = match format.get("name") {
        None => "response",
        Some(Value::String(s))
            if (1..=64).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) =>
        {
            s
        }
        Some(_) => {
            return Err(invalid(
                "output_config.format.name",
                "expected 1–64 letters, digits, underscores or hyphens",
            ))
        }
    };
    let strict = flag(format, "output_config.format", "strict", true)?;
    let mut result =
        json!({"type":"json_schema", "name":name, "schema":format["schema"], "strict":strict});
    if let Some(description) = format.get("description").filter(|v| !v.is_null()) {
        if !description.is_string() {
            return Err(invalid(
                "output_config.format.description",
                "expected a string",
            ));
        }
        result["description"] = description.clone();
    }
    Ok(Some(result))
}

/// Shape check for the top-level `thinking` config. Nothing here reaches the
/// wire — the point is that a client which MISSPELLED its extended-thinking
/// request hears about it, instead of having a silently ignored field reported
/// as a mere omission.
fn validate_thinking_config(thinking: &Value) -> Result<(), ProviderError> {
    if !thinking.is_object() {
        return Err(invalid("thinking", "expected an object"));
    }
    let kind = thinking
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("thinking.type", "expected a string"))?;
    match kind {
        "enabled" => {
            // Validated, never mapped: no budget is forwarded or enforced.
            thinking
                .get("budget_tokens")
                .and_then(Value::as_u64)
                .filter(|budget| *budget > 0)
                .ok_or_else(|| invalid("thinking.budget_tokens", "expected a positive integer"))?;
            Ok(())
        }
        "adaptive" | "disabled" => Ok(()),
        other => Err(invalid(
            "thinking.type",
            &format!("unsupported thinking type `{other}` (enabled, adaptive, disabled)"),
        )),
    }
}

/// The role to stamp on a Responses `input` message item. Both endpoints accept
/// `user`, `assistant` and `developer` (live receipts 2026-11-09, spec §R8);
/// codex rejects `system` ("System messages are not allowed", verified live).
/// System-role messages never reach here — [`convert_message`] emits them as
/// `developer` items in place.
///
/// The allowlist is closed: an unknown role sent as `user` would change WHO said
/// something, where the client cannot see it.
fn input_role(anthropic_role: &str) -> Option<&'static str> {
    match anthropic_role {
        "user" => Some("user"),
        "assistant" => Some("assistant"),
        "developer" => Some("developer"),
        _ => None,
    }
}

fn flush_text(parts: &mut Vec<Value>, text: &mut String, text_type: &str) {
    if !text.is_empty() {
        parts.push(json!({"type": text_type, "text": std::mem::take(text)}));
    }
}

fn flush_message(input: &mut Vec<Value>, parts: &mut Vec<Value>, role: &str) {
    if !parts.is_empty() {
        input.push(json!({
            "type": "message",
            "role": role,
            "content": std::mem::take(parts),
        }));
    }
}

/// A required non-empty string field of a content block.
fn nonempty_str<'a>(path: &str, block: &'a Value, field: &str) -> Result<&'a str, ProviderError> {
    block
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid(&format!("{path}.{field}"), "expected a non-empty string"))
}

fn convert_message(
    index: usize,
    message: &Value,
    flavor: ResponsesFlavor,
    count_tokens: bool,
    tools: &mut Tools,
    input: &mut Vec<Value>,
    report: &mut CompatibilityReport,
) -> Result<(), ProviderError> {
    let path = format!("messages[{index}]");
    if !message.is_object() {
        return Err(invalid(&path, "expected an object"));
    }
    let role = match message.get("role") {
        None | Some(Value::Null) => "user",
        Some(Value::String(role)) => role.as_str(),
        Some(_) => return Err(invalid(&format!("{path}.role"), "expected a string")),
    };
    if role == "system" {
        // One operator message = one `developer` item, where it was sent:
        // never merged with a neighbour, deduplicated or moved.
        let mut text = system_message_text(&path, message)?;
        let mut parts = Vec::new();
        flush_text(&mut parts, &mut text, "input_text");
        flush_message(input, &mut parts, "developer");
        return Ok(());
    }

    let out_role = input_role(role).ok_or_else(|| {
        invalid(
            &format!("{path}.role"),
            &format!("unsupported role `{role}` (user, assistant, developer, system)"),
        )
    })?;
    let text_type = if out_role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    let mut parts: Vec<Value> = Vec::new();
    let mut text = String::new();
    let mut loaded: Vec<Value> = Vec::new();

    match message.get("content") {
        None | Some(Value::Null) => {}
        Some(Value::String(content)) => text.push_str(content),
        Some(Value::Array(blocks)) => {
            for (block_index, block) in blocks.iter().enumerate() {
                let bpath = format!("{path}.content[{block_index}]");
                let block_type = block.get("type").and_then(Value::as_str).ok_or_else(|| {
                    invalid(&bpath, "expected a content block with a string `type`")
                })?;
                match block_type {
                    "text" => {
                        let value = block.get("text").and_then(Value::as_str).ok_or_else(|| {
                            invalid(&format!("{bpath}.text"), "expected a string")
                        })?;
                        // Claude Code can group several text blocks and a tool
                        // in one assistant turn. Never merge a phased message
                        // with its neighbours or apply its phase to a tool.
                        if out_role == "assistant" && !value.is_empty() {
                            if let Some(phase) = replay_phase(block, flavor) {
                                flush_text(&mut parts, &mut text, text_type);
                                flush_message(input, &mut parts, out_role);
                                input
                                    .push(json!({"type":"message", "role":out_role, "phase":phase,
                                    "content":[{"type":text_type, "text":value}]}));
                                continue;
                            }
                        }
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(value);
                    }
                    "image" => {
                        let url = image_data_url(&bpath, block, role, flavor, count_tokens)?;
                        flush_text(&mut parts, &mut text, text_type);
                        parts.push(json!({"type": "input_image", "image_url": url}));
                    }
                    // `.prd/29-audio-input.md`: the entry gate already kept
                    // audio away from a model without it; this checks the
                    // clip itself and `build_responses_body` re-checks the
                    // upstream model.
                    "audio" => {
                        let url = audio_data_url(&bpath, block, role, flavor, count_tokens)?;
                        flush_text(&mut parts, &mut text, text_type);
                        parts.push(json!({"type": "input_audio", "audio_url": url}));
                    }
                    "tool_use" => {
                        let call_id = nonempty_str(&bpath, block, "id")?;
                        let name = nonempty_str(&bpath, block, "name")?;
                        // `input` is the tool's OWN arbitrary JSON — it is
                        // serialized verbatim and never walked as content.
                        // A MISSING `input` is a call without arguments, `{}`;
                        // an explicit `null` or a non-object is malformed and
                        // refused.
                        let arguments = match block.get("input") {
                            None => "{}".to_string(),
                            Some(value) if value.is_object() => value.to_string(),
                            Some(_) => {
                                return Err(invalid(
                                    &format!("{bpath}.input"),
                                    "expected a JSON object",
                                ))
                            }
                        };
                        flush_text(&mut parts, &mut text, text_type);
                        flush_message(input, &mut parts, out_role);
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call_id,
                            "name": name,
                            "arguments": arguments,
                        }));
                    }
                    "tool_result" => {
                        let call_id = nonempty_str(&bpath, block, "tool_use_id")?;
                        let output = tool_result_output(&bpath, block, role, flavor, count_tokens)?;
                        flush_text(&mut parts, &mut text, text_type);
                        flush_message(input, &mut parts, out_role);
                        input.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": output,
                        }));
                        let definitions = tools.load(&bpath, block)?;
                        match flavor {
                            ResponsesFlavor::Codex => loaded.extend(definitions),
                            // xAI has deferred tools for alpha users only.
                            ResponsesFlavor::Grok => tools.ready.extend(definitions),
                        }
                    }
                    // Prior-turn reasoning (spec §R4). A `thinking` block
                    // whose signature llmux minted from THIS backend's own
                    // `encrypted_content` goes back as a `reasoning` item at
                    // its own position — the item that came before the call
                    // it reasoned about, exactly as the backend produced it.
                    // Anything else (an Anthropic signature, the other
                    // backend's ciphertext, an unsigned summary) is not this
                    // backend's reasoning: omitted and reported, the rest of
                    // the transcript keeping its order.
                    "thinking" | "redacted_thinking" => {
                        if role != "assistant" {
                            return Err(invalid(
                                &bpath,
                                &format!("`{block_type}` is only valid on an `assistant` message"),
                            ));
                        }
                        match replayable_reasoning(block, flavor) {
                            Some(encrypted_content) => {
                                flush_text(&mut parts, &mut text, text_type);
                                flush_message(input, &mut parts, out_role);
                                input.push(json!({
                                    "type": "reasoning",
                                    "summary": [],
                                    "encrypted_content": encrypted_content,
                                }));
                            }
                            None => report.omit(if block_type == "thinking" {
                                "thinking"
                            } else {
                                "redacted_thinking"
                            }),
                        }
                    }
                    // The text of that turn says what its search found.
                    "server_tool_use" if role == "assistant" => report.omit("server_tool_use"),
                    "web_search_tool_result" if role == "assistant" => {
                        report.omit("web_search_tool_result")
                    }
                    other => {
                        return Err(invalid(
                            &format!("{bpath}.type"),
                            &format!("unsupported content block type `{other}`"),
                        ))
                    }
                }
            }
        }
        Some(_) => {
            return Err(invalid(
                &format!("{path}.content"),
                "expected a string or an array of content blocks",
            ))
        }
    }
    // In `tools` they would change the prompt's start: Codex then drops the
    // earlier reasoning (`prefix_mismatch`, gpt-6.2-sol) and its cached prompt.
    if !loaded.is_empty() {
        input.push(json!({"type": "additional_tools", "role": "developer", "tools": loaded}));
    }
    flush_text(&mut parts, &mut text, text_type);
    flush_message(input, &mut parts, out_role);
    Ok(())
}

/// Text of a `role: "system"` message (its text blocks joined by `\n`), for
/// the in-place `developer` item. Only text is carried: an image (or anything
/// else) in an operator message is an error rather than a disappearance.
/// Shared with the gemini translator, which carries the same text in place.
pub(crate) fn system_message_text(path: &str, message: &Value) -> Result<String, ProviderError> {
    match message.get("content") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for (index, block) in blocks.iter().enumerate() {
                let bpath = format!("{path}.content[{index}]");
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = block.get("text").and_then(Value::as_str).ok_or_else(|| {
                            invalid(&format!("{bpath}.text"), "expected a string")
                        })?;
                        parts.push(text.to_string());
                    }
                    Some(other) => {
                        return Err(invalid(
                            &format!("{bpath}.type"),
                            &format!("a system message carries text only (got `{other}`)"),
                        ))
                    }
                    None => {
                        return Err(invalid(
                            &bpath,
                            "expected a content block with a string `type`",
                        ))
                    }
                }
            }
            Ok(parts.join("\n"))
        }
        Some(_) => Err(invalid(
            &format!("{path}.content"),
            "expected a string or an array of text blocks",
        )),
    }
}

/// The line Claude Code puts first in its top-level `system`:
/// `x-anthropic-billing-header: cc_version=…; cc_entrypoint=…;`. It is
/// Anthropic billing metadata, not an instruction, so the non-Anthropic
/// translators leave it out (spec §R8).
const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";

/// `text` without a LEADING billing-header line. Only the first line is
/// looked at, and only when it starts with [`BILLING_HEADER_PREFIX`]: the
/// same words anywhere else (a quote, a later line) are client text and stay.
/// A block that was only the header comes back empty.
pub(crate) fn without_billing_header(text: &str) -> &str {
    if !text.starts_with(BILLING_HEADER_PREFIX) {
        return text;
    }
    text.split_once('\n').map_or("", |(_, rest)| rest)
}

/// Compose `instructions` from the top-level `system` field — and only from
/// it, so the value is identical on every turn of a conversation (a
/// mid-conversation `role:"system"` message is an in-place `developer` item,
/// see [`convert_message`]). Text blocks join with `\n`; the billing-header
/// line is left out ([`without_billing_header`]).
fn build_instructions(system: Option<&Value>) -> Result<String, ProviderError> {
    let mut parts: Vec<String> = Vec::new();
    match system {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            let text = without_billing_header(text);
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
        Some(Value::Array(blocks)) => {
            for (index, block) in blocks.iter().enumerate() {
                let bpath = format!("system[{index}]");
                match block.get("type").and_then(Value::as_str) {
                    // Absent `type` is tolerated for the historical
                    // `{"text": …}` shape; a NAMED non-text type is not.
                    Some("text") | None => {
                        let text = block.get("text").and_then(Value::as_str).ok_or_else(|| {
                            invalid(&format!("{bpath}.text"), "expected a string")
                        })?;
                        let text = without_billing_header(text);
                        if !text.is_empty() {
                            parts.push(text.to_string());
                        }
                    }
                    Some(other) => {
                        return Err(invalid(
                            &format!("{bpath}.type"),
                            &format!("`system` carries text only (got `{other}`)"),
                        ))
                    }
                }
            }
        }
        Some(_) => {
            return Err(invalid(
                "system",
                "expected a string or an array of text blocks",
            ))
        }
    }
    Ok(parts.join("\n"))
}

/// Anthropic `image` block → the `input_image.image_url` data URL both
/// endpoints accept (live receipt: base64 PNG answered on codex AND grok).
///
/// The bytes are forwarded verbatim for every media type the flavor's gateway
/// accepts ([`passthrough_media_types`]) and re-encoded as PNG only where it
/// does not ([`converted_media_types`]).
/// The `audio_url` data URL for a Messages `audio` block: user messages only,
/// base64 only, Codex's formats and 50 MiB limit ([`crate::audio`]). Grok
/// takes no audio; `count_tokens` has no estimate for it.
fn audio_data_url(
    path: &str,
    block: &Value,
    role: &str,
    flavor: ResponsesFlavor,
    count_tokens: bool,
) -> Result<String, ProviderError> {
    if flavor == ResponsesFlavor::Grok {
        return Err(invalid(path, "grok does not take audio input"));
    }
    if count_tokens {
        return Err(invalid(
            path,
            "audio input has no reliable token estimate; count_tokens does not support it",
        ));
    }
    if role != "user" {
        return Err(invalid(
            path,
            &format!("audio blocks are only supported on `user` messages (got role `{role}`)"),
        ));
    }
    let source = block
        .get("source")
        .filter(|source| source.is_object())
        .ok_or_else(|| invalid(&format!("{path}.source"), "expected an object"))?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return Err(invalid(
            &format!("{path}.source.type"),
            "audio must be a `base64` source",
        ));
    }
    let media_type = source
        .get("media_type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(&format!("{path}.source.media_type"), "expected a string"))?;
    let data = source
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(&format!("{path}.source.data"), "expected a string"))?;
    let canonical =
        crate::audio::check_clip(media_type, data).map_err(|detail| invalid(path, &detail))?;
    Ok(crate::audio::data_url(canonical, data))
}

/// Whether a converted `input` carries an `input_audio` part.
fn has_input_audio(input: &[Value]) -> bool {
    input.iter().any(|item| {
        item.get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().any(|p| p["type"] == "input_audio"))
    })
}

fn image_data_url(
    path: &str,
    block: &Value,
    role: &str,
    flavor: ResponsesFlavor,
    count_tokens: bool,
) -> Result<String, ProviderError> {
    if count_tokens {
        return Err(invalid(
            path,
            "image input has no reliable token estimate; count_tokens does not support it",
        ));
    }
    if role != "user" {
        return Err(invalid(
            path,
            &format!("image blocks are only supported on `user` messages (got role `{role}`)"),
        ));
    }
    let source = block
        .get("source")
        .filter(|source| source.is_object())
        .ok_or_else(|| invalid(&format!("{path}.source"), "expected an object"))?;
    let source_type = source
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(&format!("{path}.source.type"), "expected a string"))?;
    match source_type {
        "base64" => {
            let media_type = source
                .get("media_type")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    invalid(&format!("{path}.source.media_type"), "expected a string")
                })?;
            let converts = converted_media_types(flavor).contains(&media_type);
            if !converts && !passthrough_media_types(flavor).contains(&media_type) {
                // The accepted set is per flavor, so the message names WHICH
                // flavor refused and what it would have taken — the two facts
                // a client needs to fix the request without guessing.
                return Err(invalid(
                    &format!("{path}.source.media_type"),
                    &format!(
                        "unsupported image media type `{media_type}` ({} accepts {})",
                        flavor.label(),
                        accepted_image_media_types(flavor)
                    ),
                ));
            }
            let data = nonempty_str(&format!("{path}.source"), source, "data")?;
            // Reject an over-cap payload from its ENCODED length first, so a
            // huge blob is never decoded into memory to be refused.
            let decoded_len = data.len() / 4 * 3;
            if decoded_len > MAX_IMAGE_BYTES {
                return Err(oversized(path));
            }
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|_| {
                    // The payload itself never enters the message.
                    invalid(&format!("{path}.source.data"), "not valid base64")
                })?;
            if decoded.len() > MAX_IMAGE_BYTES {
                return Err(oversized(path));
            }
            if converts {
                let png = convert_to_png(path, media_type, &decoded, flavor)?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(png);
                return Ok(format!("data:image/png;base64,{encoded}"));
            }
            // Untouched bytes for every type the gateway takes as-is: the
            // ORIGINAL base64 is reused, so a passthrough image is byte-for-byte
            // what the client sent.
            Ok(format!("data:{media_type};base64,{data}"))
        }
        // Fetching the URL would make llmux an SSRF proxy for the client, and
        // the reference codex client refuses remote image URLs outright.
        "url" => Err(invalid(
            &format!("{path}.source.type"),
            "remote image URLs are not supported; send the image as base64",
        )),
        other => Err(invalid(
            &format!("{path}.source.type"),
            &format!("unsupported image source type `{other}`"),
        )),
    }
}

fn oversized(path: &str) -> ProviderError {
    invalid(
        path,
        &format!(
            "decoded image exceeds the {} MiB limit",
            MAX_IMAGE_BYTES / (1024 * 1024)
        ),
    )
}

/// A `Write` sink that refuses to grow past `cap`.
///
/// WHERE the cap is enforced is the point: encoding first and checking the
/// length afterwards would allocate the oversized PNG in full, which is the
/// allocation the cap exists to prevent. The first write that would cross the
/// cap fails and the encoder aborts.
///
/// Precisely what is bounded: the RETAINED PNG payload (`bytes.len()`) never
/// exceeds `cap`. Two things are NOT bounded by `cap` and must not be claimed
/// as such — the `Vec`'s allocated *capacity*, which grows by amortized
/// doubling and can reach nearly `2 × cap`, and the encoder's internal
/// deflate/filter buffers, which are the `png` crate's own and sized by it.
/// Both are proportional to `cap`, not to the attacker's declared size.
struct CappedWriter {
    bytes: Vec<u8>,
    cap: usize,
    /// Set when a write was refused, so the caller can tell "too big" from a
    /// genuine encoder failure instead of guessing from an IO error.
    exceeded: bool,
}

impl CappedWriter {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cap,
            exceeded: false,
        }
    }
}

impl Write for CappedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(buf.len()) > self.cap {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "encoded image exceeds the size cap",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Re-encode `bytes` as PNG for the one (flavor, media type) pair that needs
/// it: grok + GIF.
///
/// Adding a future pair is one arm here plus one entry in
/// [`converted_media_types`] — the two lists that together define "llmux
/// converts this".
fn convert_to_png(
    path: &str,
    media_type: &str,
    bytes: &[u8],
    flavor: ResponsesFlavor,
) -> Result<Vec<u8>, ProviderError> {
    match (flavor, media_type) {
        (ResponsesFlavor::Grok, "image/gif") => {
            gif_to_png(path, bytes, MAX_IMAGE_BYTES, MAX_DECODED_IMAGE_BYTES)
        }
        // Only reachable by adding a `converted_media_types` entry without a
        // converter: a typed 400 in a request path, never a panic.
        _ => Err(invalid(
            &format!("{path}.source.media_type"),
            &format!(
                "`{media_type}` is listed as converted for {} but has no converter",
                flavor.label()
            ),
        )),
    }
}

/// Decode a static GIF and re-encode it as PNG, inside an explicit budget.
///
/// **Why this exists:** the grok gateway is the one backend that refuses a
/// format Anthropic accepts. Live probe 2026-09-17: a GIF `input_image` came
/// back `400 {"code":"invalid_image", … "Downloaded response does not contain
/// a valid JPG, PNG, WebP, or ICO image."}`, while the same request with png,
/// jpeg or webp answered 200. PNG is receipt-verified on that gateway (spec
/// §1), so the GIF's pixels travel as PNG rather than as a 400 the user has
/// to fix by hand.
///
/// Relabelling the bytes `image/png` would not be a fix — the backend parses
/// them, not the label — so the pixels are really decoded and re-encoded.
/// GIF is palette-indexed with an optional transparent index; the decoder
/// hands back composited RGBA, and that is what the PNG carries, so alpha
/// survives.
///
/// **Budgets**, each enforced BEFORE the memory it guards is allocated:
///
/// * `max_alloc_bytes` bounds the decoded frame, computed from the logical
///   screen descriptor's `width × height × 4`. The caller's compressed-size
///   cap proves nothing here: a 99-byte GIF can declare 65535×65535 (a 16 GiB
///   frame). This check is the only size limit on the path — the `gif`
///   backend's own per-frame default never applies to it (see
///   [`MAX_DECODED_IMAGE_BYTES`]) — so every oversized image is refused here,
///   by dimensions.
/// * `max_output_bytes` bounds the PNG payload, enforced by [`CappedWriter`]
///   *during* encoding rather than by measuring a finished buffer.
/// * animation is refused outright — one PNG cannot carry the frames, and
///   forwarding frame 0 would hand the model a still the user never sent.
///
/// Errors name the field path and never the payload.
fn gif_to_png(
    path: &str,
    gif: &[u8],
    max_output_bytes: usize,
    max_alloc_bytes: u64,
) -> Result<Vec<u8>, ProviderError> {
    let corrupt = || invalid(&format!("{path}.source.data"), "not a decodable GIF image");
    // Header only: no pixel buffer exists yet.
    let mut decoder = GifDecoder::new(Cursor::new(gif)).map_err(|_| corrupt())?;
    // The frame count comes from the container's own block chain because
    // neither `image` nor its `gif` backend will answer the question:
    // `GifDecoder::read_image` composites frame 0 and returns `Ok` on a
    // hundred-frame animation (image 0.25.10 `codecs/gif.rs:113`). A converter
    // that only asked "does it decode?" would forward that first frame as if
    // it were the image the user sent.
    match gif_frame_count(gif) {
        Some(1) => {}
        Some(0) | None => return Err(corrupt()),
        Some(_) => {
            return Err(invalid(
                &format!("{path}.source.data"),
                "animated GIF is not supported: a PNG cannot carry the frames and llmux will \
                 not silently forward only the first — send a still image",
            ))
        }
    }
    let (width, height) = decoder.dimensions();
    let color = decoder.color_type();
    // Saturating `width × height × bytes_per_pixel` of the frame that is about
    // to be allocated, checked against the budget while it is still a number.
    let needed = decoder.total_bytes();
    if needed > max_alloc_bytes {
        return Err(too_large_to_decode(
            path,
            width,
            height,
            needed,
            max_alloc_bytes,
        ));
    }
    // `usize` can be narrower than `u64` (32-bit targets); a frame that does
    // not fit the address space takes the same refusal as one over budget.
    let Ok(frame_len) = usize::try_from(needed) else {
        return Err(too_large_to_decode(
            path,
            width,
            height,
            needed,
            max_alloc_bytes,
        ));
    };
    // Defense in depth for the same budget, and here it is load-bearing too:
    // the GIF decoder's off-screen compositing path reserves its extra frame
    // buffer against `Limits::max_alloc` before allocating it (image 0.25.10
    // `codecs/gif.rs:174`), which the explicit check above cannot see.
    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(max_alloc_bytes);
    decoder
        .set_limits(limits)
        .map_err(|_| too_large_to_decode(path, width, height, needed, max_alloc_bytes))?;

    let mut frame = vec![0u8; frame_len];
    decoder.read_image(&mut frame).map_err(|_| corrupt())?;

    let mut sink = CappedWriter::new(max_output_bytes);
    let encoded = PngEncoder::new(&mut sink).write_image(&frame, width, height, color.into());
    if encoded.is_err() {
        return Err(if sink.exceeded {
            invalid(
                path,
                &format!(
                    "image exceeds the {} MiB limit after the GIF→PNG conversion",
                    max_output_bytes / (1024 * 1024)
                ),
            )
        } else {
            invalid(
                &format!("{path}.source.data"),
                "GIF could not be re-encoded as PNG",
            )
        });
    }
    Ok(sink.bytes)
}

/// How many image frames the GIF container declares, or `None` when the block
/// chain cannot be walked to its end.
///
/// This is the ANIMATION check, and it allocates nothing: the walk only jumps
/// over the lengths the container itself declares (a color table is
/// `3 × 2^(n+1)` bytes; a pixel/extension payload is a chain of
/// length-prefixed sub-blocks ending in a zero length).
///
/// `None` means bytes are MISSING — a sub-block runs past the end, or a byte
/// where a block introducer belongs is not one — so the frame count is
/// unknowable. The caller must refuse: silently under-counting a truncated
/// animation is the one failure mode that would forward frame 0 as the whole
/// image. A stream that simply ends at a block boundary without the `0x3B`
/// trailer is complete enough to count.
fn gif_frame_count(gif: &[u8]) -> Option<usize> {
    /// `GIF87a` / `GIF89a`.
    const SIGNATURE: usize = 6;
    /// Logical screen descriptor: width, height, packed, background, aspect.
    const SCREEN_DESCRIPTOR: usize = 7;
    /// Image descriptor after its `0x2C` introducer: left, top, width,
    /// height, packed.
    const IMAGE_DESCRIPTOR: usize = 9;

    /// Bytes of color table a packed field declares (bit 7 = present, low 3
    /// bits = size exponent), or 0 when there is none.
    fn color_table_len(packed: u8) -> usize {
        if packed & 0x80 == 0 {
            0
        } else {
            3usize << ((packed & 0x07) + 1)
        }
    }

    /// Offset just past a chain of length-prefixed data sub-blocks.
    fn skip_sub_blocks(gif: &[u8], mut offset: usize) -> Option<usize> {
        loop {
            let len = usize::from(*gif.get(offset)?);
            offset = offset.checked_add(1)?.checked_add(len)?;
            if offset > gif.len() {
                return None;
            }
            if len == 0 {
                return Some(offset);
            }
        }
    }

    if gif.len() < SIGNATURE + SCREEN_DESCRIPTOR || &gif[..3] != b"GIF" {
        return None;
    }
    let mut offset = SIGNATURE + SCREEN_DESCRIPTOR + color_table_len(gif[SIGNATURE + 4]);
    let mut frames = 0usize;
    loop {
        let Some(&block) = gif.get(offset) else {
            // Ends at a block boundary: no trailer, but no missing bytes
            // either, so the count is whole.
            return Some(frames);
        };
        match block {
            // Trailer: the container ends here; trailing bytes are not ours.
            0x3B => return Some(frames),
            // Extension: a label byte, then sub-blocks.
            0x21 => offset = skip_sub_blocks(gif, offset.checked_add(2)?)?,
            // Image descriptor — the thing being counted.
            0x2C => {
                let descriptor = offset.checked_add(1)?;
                let packed = *gif.get(descriptor.checked_add(IMAGE_DESCRIPTOR - 1)?)?;
                // …then an optional local color table, the LZW minimum code
                // size, and the pixel sub-blocks.
                offset = skip_sub_blocks(
                    gif,
                    descriptor
                        .checked_add(IMAGE_DESCRIPTOR)?
                        .checked_add(color_table_len(packed))?
                        .checked_add(1)?,
                )?;
                frames = frames.checked_add(1)?;
            }
            // Not a block introducer: a malformed container has no knowable
            // frame count.
            _ => return None,
        }
    }
}

/// Refusal for a frame that would not fit the decode budget. Dimensions are
/// metadata, not payload, and naming them is what lets a user resize.
fn too_large_to_decode(
    path: &str,
    width: u32,
    height: u32,
    needed: u64,
    budget: u64,
) -> ProviderError {
    invalid(
        &format!("{path}.source"),
        &format!(
            "image is {width}×{height}, which needs {} MiB to decode (limit {} MiB)",
            needed / (1024 * 1024),
            budget / (1024 * 1024)
        ),
    )
}

/// `tool_result` → the `function_call_output.output` value: a plain string when
/// the result is text (the historical shape), or the content-item array both
/// endpoints accept when it carries images (live receipt: nested
/// `input_image` answered on codex AND grok).
fn tool_result_output(
    path: &str,
    block: &Value,
    role: &str,
    flavor: ResponsesFlavor,
    count_tokens: bool,
) -> Result<Value, ProviderError> {
    let is_error = flag(block, path, "is_error", false)?;

    let mut texts: Vec<String> = Vec::new();
    let mut parts: Vec<Value> = Vec::new();
    let mut has_image = false;
    let push_text = |text: String, parts: &mut Vec<Value>, texts: &mut Vec<String>| {
        texts.push(text.clone());
        parts.push(json!({"type": "input_text", "text": text}));
    };

    match block.get("content") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => push_text(text.clone(), &mut parts, &mut texts),
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let ipath = format!("{path}.content[{index}]");
                let item_type = item.get("type").and_then(Value::as_str).ok_or_else(|| {
                    invalid(&ipath, "expected a content block with a string `type`")
                })?;
                match item_type {
                    "text" => {
                        let text = item.get("text").and_then(Value::as_str).ok_or_else(|| {
                            invalid(&format!("{ipath}.text"), "expected a string")
                        })?;
                        push_text(text.to_string(), &mut parts, &mut texts);
                    }
                    "image" => {
                        let url = image_data_url(&ipath, item, role, flavor, count_tokens)?;
                        has_image = true;
                        parts.push(json!({"type": "input_image", "image_url": url}));
                    }
                    "tool_reference" => {
                        let name = nonempty_str(&ipath, item, "tool_name")?;
                        push_text(format!("Loaded: {name}"), &mut parts, &mut texts);
                    }
                    other => {
                        return Err(invalid(
                            &format!("{ipath}.type"),
                            &format!("unsupported tool_result content type `{other}`"),
                        ))
                    }
                }
            }
        }
        Some(_) => {
            return Err(invalid(
                &format!("{path}.content"),
                "expected a string or an array of content blocks",
            ))
        }
    }

    if has_image {
        if is_error {
            parts.insert(
                0,
                json!({"type": "input_text", "text": TOOL_RESULT_ERROR_MARKER}),
            );
        }
        return Ok(Value::Array(parts));
    }
    let text = texts.join("\n");
    Ok(Value::String(if is_error {
        format!("{TOOL_RESULT_ERROR_MARKER}\n{text}")
    } else {
        text
    }))
}

/// The request's tools, by when the model may see them. Claude Code
/// names its deferred tools (`defer_loading: true`) in the text only. The
/// definition of one counts from the `tool_reference` that loads it.
#[derive(Default)]
struct Tools {
    ready: Vec<Value>,
    /// The definitions that wait for their reference, by name: a client can send
    /// ten thousands of both.
    deferred: HashMap<String, VecDeque<Value>>,
    /// The names of the ready and of the loaded ones.
    callable: HashSet<String>,
    /// The name of the search that the backend runs.
    hosted: Option<String>,
}

impl Tools {
    /// The definitions that the references in one `tool_result` load, each
    /// tool once.
    fn load(&mut self, path: &str, result: &Value) -> Result<Vec<Value>, ProviderError> {
        let mut definitions = Vec::new();
        let content = result["content"].as_array().into_iter().flatten();
        for (index, item) in content.enumerate() {
            if item["type"] != "tool_reference" {
                continue;
            }
            let path = format!("{path}.content[{index}]");
            let name = nonempty_str(&path, item, "tool_name")?;
            if let Some(definition) = self.deferred.get_mut(name).and_then(VecDeque::pop_front) {
                definitions.push(definition);
                self.callable.insert(name.to_owned());
            } else if !self.callable.contains(name) {
                return Err(not_a_tool(&format!("{path}.tool_name"), name));
            }
        }
        Ok(definitions)
    }
}

fn not_a_tool(path: &str, name: &str) -> ProviderError {
    invalid(path, &format!("`{name}` is not among the request's tools"))
}

/// Anthropic's `web_search_*` tool, which its servers run, as the search that
/// the servers of the backend run. Both providers' guides have the domains in
/// `filters` and the place beside it.
fn hosted_search(tool: &Value, flavor: ResponsesFlavor, report: &mut CompatibilityReport) -> Value {
    let given = |field: &str| tool.get(field).filter(|value| !value.is_null());
    let mut search = json!({"type": "web_search"});
    if let Some(domains) = given("allowed_domains") {
        search["filters"]["allowed_domains"] = domains.clone();
    }
    if let Some(domains) = given("blocked_domains") {
        let blocked = match flavor {
            ResponsesFlavor::Codex => {
                // OpenAI's guide has the field, the types of its SDK do not.
                report.warn("web_search.blocked_domains");
                "blocked_domains"
            }
            ResponsesFlavor::Grok => "excluded_domains",
        };
        search["filters"][blocked] = domains.clone();
    }
    if let Some(place) = given("user_location") {
        search["user_location"] = place.clone();
    }
    if given("max_uses").is_some() {
        // No field for it is verified on either backend.
        report.omit("web_search.max_uses");
    }
    search
}

fn is_hosted_search(tool: &Value) -> bool {
    tool["type"] == "web_search"
}

/// The other tools that Anthropic runs. As a function, a call would go to a
/// client that cannot run it.
const NOT_HOSTED: [&str; 3] = ["web_fetch_", "code_execution_", "advisor_"];

/// Anthropic `tools[]` → Responses tools. A nameless entry is an error:
/// dropping it would leave the model announcing a capability that silently
/// does not exist.
fn convert_tools(
    given: &Value,
    flavor: ResponsesFlavor,
    report: &mut CompatibilityReport,
) -> Result<Tools, ProviderError> {
    let given = given
        .as_array()
        .ok_or_else(|| invalid("tools", "expected an array"))?;
    let mut tools = Tools::default();
    let (mut ready, mut deferred) = (Vec::new(), Vec::new());
    let mut searched_upstream = false;
    for (index, tool) in given.iter().enumerate() {
        let path = format!("tools[{index}]");
        if !tool.is_object() {
            return Err(invalid(&path, "expected an object"));
        }
        let kind = tool["type"].as_str().unwrap_or_default();
        if kind.starts_with("tool_search_tool_") {
            searched_upstream = true;
            continue;
        }
        if NOT_HOSTED.iter().any(|tool| kind.starts_with(tool)) {
            report.omit("server_tools");
            continue;
        }
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                invalid(
                    &format!("{path}.name"),
                    "expected a non-empty string (server-side tools cannot be forwarded)",
                )
            })?;
        if kind.starts_with("web_search_") {
            tools.hosted = Some(name.to_owned());
            ready.push((name, hosted_search(tool, flavor, report)));
            continue;
        }
        let mut function = Map::new();
        function.insert("type".into(), json!("function"));
        function.insert("name".into(), json!(name));
        match tool.get("description") {
            None | Some(Value::Null) => {}
            Some(Value::String(description)) => {
                function.insert("description".into(), json!(description));
            }
            Some(_) => return Err(invalid(&format!("{path}.description"), "expected a string")),
        }
        let parameters = match tool.get("input_schema") {
            None | Some(Value::Null) => json!({"type": "object", "properties": {}}),
            Some(schema) if schema.is_object() => schema.clone(),
            Some(_) => {
                return Err(invalid(
                    &format!("{path}.input_schema"),
                    "expected a JSON Schema object",
                ))
            }
        };
        function.insert("parameters".into(), parameters);
        function.insert("strict".into(), json!(flag(tool, &path, "strict", false)?));
        let group = if flag(tool, &path, "defer_loading", false)? {
            &mut deferred
        } else {
            &mut ready
        };
        group.push((name, Value::Object(function)));
    }
    // Anthropic's own search has no counterpart here, and nothing else would
    // load the deferred tools: the model gets them all.
    if searched_upstream {
        ready.append(&mut deferred);
    }
    for (name, function) in ready {
        tools.callable.insert(name.to_owned());
        tools.ready.push(function);
    }
    for (name, function) in deferred {
        let waiting = tools.deferred.entry(name.to_owned());
        waiting.or_default().push_back(function);
    }
    Ok(tools)
}

/// Anthropic `tool_choice` → `(tool_choice, parallel_tool_calls)`.
/// `auto`→`"auto"`, `any`→`"required"`, `none`→`"none"`,
/// `tool{name}`→ the flat `{"type":"function","name":…}` selector (live receipt:
/// answered with a call to exactly that function on codex AND grok).
/// xAI documents none for its own search. A search that has to run goes up as
/// the only tool, which is what `"required"` then means.
fn convert_tool_choice(
    choice: &Value,
    tools: &mut Tools,
    input: &mut Vec<Value>,
) -> Result<(Option<Value>, Option<bool>), ProviderError> {
    if !choice.is_object() {
        return Err(invalid(
            "tool_choice",
            "expected an object such as {\"type\": \"auto\"}",
        ));
    }
    let parallel = match choice.get("disable_parallel_tool_use") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(disabled)) => Some(!disabled),
        Some(_) => {
            return Err(invalid(
                "tool_choice.disable_parallel_tool_use",
                "expected a boolean",
            ))
        }
    };
    let choice_type = choice
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("tool_choice.type", "expected a string"))?;
    let requires_tools = |kind: &str| {
        if tools.callable.is_empty() {
            Err(invalid(
                "tool_choice",
                &format!("`{kind}` requires a non-empty `tools` array"),
            ))
        } else {
            Ok(())
        }
    };
    let translated = match choice_type {
        "auto" => json!("auto"),
        "any" => {
            requires_tools("any")?;
            json!("required")
        }
        "none" => json!("none"),
        "tool" => {
            requires_tools("tool")?;
            let name = choice
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| invalid("tool_choice.name", "expected a non-empty string"))?;
            if !tools.callable.contains(name) {
                return Err(not_a_tool("tool_choice.name", name));
            }
            if tools.hosted.as_deref() == Some(name) {
                tools.ready.retain(is_hosted_search);
                input.retain(|item| item["type"] != "additional_tools");
                json!("required")
            } else {
                json!({"type": "function", "name": name})
            }
        }
        other => {
            return Err(invalid(
                "tool_choice.type",
                &format!("unsupported tool_choice type `{other}`"),
            ))
        }
    };
    Ok((Some(translated), parallel))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ResponsesFlavor::{Codex, Grok};

    /// A 1x1-ish base64 payload. Passthrough payloads are forwarded verbatim,
    /// so the converter validates encoding + media type + size and never the
    /// pixels: any valid base64 stands in for a passthrough image.
    const PNG_B64: &str = "aGVsbG8sIHBuZw==";

    /// A synthetic 4×3 **static** GIF whose palette index 0 is declared
    /// transparent, so [`GIF_RGBA_PIXELS`] carries eleven distinct colours and
    /// one fully transparent sample — a conversion that dropped, flattened or
    /// premultiplied alpha fails instead of reaching a user. No user data:
    /// every byte comes from the literals below.
    ///
    /// ```python
    /// from PIL import Image
    /// pal = [(0,0,0),(255,0,0),(0,255,0),(0,0,255),(255,255,0),(0,255,255),
    ///        (255,0,255),(255,255,255),(16,32,48),(200,100,50),(9,9,9),(7,8,9)]
    /// im = Image.new("P", (4, 3))
    /// im.putpalette([c for rgb in pal for c in rgb] + [0] * (768 - 3 * len(pal)))
    /// im.putdata([1, 2, 3, 4, 0, 6, 7, 8, 9, 10, 11, 5])
    /// im.save("static.gif", format="GIF", transparency=0)
    /// ```
    const GIF_B64: &str = "R0lGODlhBAADAIMAAAAAAP8AAAD/AAAA////AAD///8A/////xAgMMhkMgkJCQcICQAAAAAAAAAAAAAAACH5BAEAAAAALAAAAAAEAAMAAAgQAAMIGEAAgIEDCBIoWFAgIAA7";

    /// The RGBA pixels [`GIF_B64`] encodes, row-major, as **Pillow** reads
    /// them back (`Image.open(…).convert("RGBA")`) — an independent decoder,
    /// not the crate under test.
    const GIF_RGBA_PIXELS: [[u8; 4]; 12] = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 0, 255],
        [0, 0, 0, 0],
        [255, 0, 255, 255],
        [255, 255, 255, 255],
        [16, 32, 48, 255],
        [200, 100, 50, 255],
        [9, 9, 9, 255],
        [7, 8, 9, 255],
        [0, 255, 255, 255],
    ];

    /// A synthetic 2-frame animated GIF (2×2). One PNG cannot carry two
    /// frames, so converting it would substitute a still the user never sent.
    ///
    /// ```python
    /// from PIL import Image
    /// pal = [255, 0, 0, 0, 255, 0] + [0] * 762
    /// a = Image.new("P", (2, 2)); a.putpalette(pal); a.putdata([0, 1, 0, 1])
    /// b = Image.new("P", (2, 2)); b.putpalette(pal); b.putdata([1, 0, 1, 0])
    /// a.save("anim.gif", format="GIF", save_all=True, append_images=[b],
    ///        duration=100, loop=0)
    /// ```
    const GIF_ANIMATED_B64: &str = "R0lGODlhAgACAIEAAP8AAAD/AAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQACgAAACwAAAAAAgACAAAIBgABBBAYEAAh+QQBCgACACwAAAAAAgACAIH/AAAA/wAAAAAAAAAIBgADABAYEAA7";

    /// The raw bytes behind a `data:image/png;base64,…` URL.
    fn png_from_data_url(url: &str) -> Vec<u8> {
        let payload = url
            .strip_prefix("data:image/png;base64,")
            .unwrap_or_else(|| panic!("expected a png data URL: {}", &url[..url.len().min(40)]));
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("data URL base64")
    }

    /// The single image data URL a one-image user turn produces.
    fn single_image_url(media_type: &str, data: &str, flavor: ResponsesFlavor) -> String {
        let body = json!({"messages": [{"role": "user", "content": [
            image_block(media_type, data),
        ]}]});
        build(&body, flavor)["input"][0]["content"][0]["image_url"]
            .as_str()
            .expect("image_url")
            .to_string()
    }

    const PLAN: RequestPlan<'static> = RequestPlan {
        upstream_model: "test-model",
        effort: None,
        priority_tier: false,
    };

    fn build(body: &Value, flavor: ResponsesFlavor) -> Value {
        build_responses_body(body, &PLAN, flavor).expect("build").0
    }

    /// The `InvalidRequest` message for a body that must be refused.
    fn reject(body: &Value, flavor: ResponsesFlavor) -> String {
        reject_with(body, &PLAN, flavor)
    }

    fn image_block(media_type: &str, data: &str) -> Value {
        json!({"type": "image", "source": {
            "type": "base64", "media_type": media_type, "data": data}})
    }

    fn report(body: &Value, flavor: ResponsesFlavor) -> CompatibilityReport {
        validate_request(body, flavor, false).expect("validate")
    }

    // ---- R1: images ----

    #[test]
    fn user_images_become_data_url_parts_in_transcript_order() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "before"},
            image_block("image/png", PNG_B64),
            {"type": "text", "text": "after"},
        ]}]});
        for flavor in [Codex, Grok] {
            let upstream = build(&body, flavor);
            let content = &upstream["input"][0]["content"];
            assert_eq!(
                upstream["input"].as_array().map(Vec::len),
                Some(1),
                "one message item carries the interleaved parts"
            );
            assert_eq!(content[0], json!({"type": "input_text", "text": "before"}));
            assert_eq!(
                content[1],
                json!({"type": "input_image",
                       "image_url": format!("data:image/png;base64,{PNG_B64}")}),
                "flat data-URL image_url, never the Chat-Completions nesting"
            );
            assert_eq!(
                content[2],
                json!({"type": "input_text", "text": "after"}),
                "text after the image keeps its position ({flavor:?})"
            );
        }
    }

    #[test]
    fn tool_result_images_become_a_nested_output_array() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1", "content": [
                {"type": "text", "text": "screenshot:"},
                image_block("image/jpeg", PNG_B64),
            ]},
        ]}]});
        let upstream = build(&body, Codex);
        let item = &upstream["input"][0];
        assert_eq!(item["type"], "function_call_output");
        assert_eq!(item["call_id"], "call_1");
        assert_eq!(
            item["output"],
            json!([
                {"type": "input_text", "text": "screenshot:"},
                {"type": "input_image", "image_url": format!("data:image/jpeg;base64,{PNG_B64}")},
            ]),
            "the image inside a tool result survives instead of being flattened away"
        );
    }

    // ---- R1a: image formats ----

    #[test]
    fn each_flavor_accepts_exactly_the_media_types_its_gateway_answered() {
        // Live probes 2026-09-17 (spec §R1a): codex answered 200 to png,
        // jpeg, webp AND gif; grok answered 200 to png, jpeg and webp and
        // refused gif with `{"code":"invalid_image", … "Downloaded response
        // does not contain a valid JPG, PNG, WebP, or ICO image."}`. These
        // two lists ARE the contract, so they are pinned here rather than
        // only exercised through the table-driven tests below — which iterate
        // the lists and so could not notice one shrinking.
        assert_eq!(
            passthrough_media_types(Codex),
            ["image/png", "image/jpeg", "image/webp", "image/gif"]
        );
        assert!(
            converted_media_types(Codex).is_empty(),
            "codex takes all four Anthropic formats verbatim"
        );
        assert_eq!(
            passthrough_media_types(Grok),
            ["image/png", "image/jpeg", "image/webp"]
        );
        assert_eq!(converted_media_types(Grok), ["image/gif"]);
    }

    #[test]
    fn every_passthrough_media_type_is_forwarded_byte_identical() {
        // llmux decodes only what it must: a passthrough type keeps the
        // client's exact base64 — no re-encode, no recompression, no chance of
        // changing an image the user did not ask to change. Nothing parses the
        // payload on this path, which is why one stand-in blob covers the
        // whole table.
        for flavor in [Codex, Grok] {
            for media_type in passthrough_media_types(flavor) {
                assert_eq!(
                    single_image_url(media_type, PNG_B64, flavor),
                    format!("data:{media_type};base64,{PNG_B64}"),
                    "{media_type} under {flavor:?} travels untouched"
                );
            }
        }
    }

    #[test]
    fn codex_forwards_a_real_gif_verbatim_instead_of_converting_it() {
        // The gateway answered 200 to a GIF, so converting would be work that
        // buys nothing and risks changing the user's pixels. Asserted on the
        // real fixture (not the stand-in blob) so a stray decode-and-re-encode
        // would show up as a changed payload.
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "before"},
            image_block("image/gif", GIF_B64),
            {"type": "text", "text": "after"},
        ]}]});
        let content = &build(&body, Codex)["input"][0]["content"];
        assert_eq!(content[0], json!({"type": "input_text", "text": "before"}));
        assert_eq!(
            content[1],
            json!({"type": "input_image",
                   "image_url": format!("data:image/gif;base64,{GIF_B64}")}),
            "the gif's own media type and bytes reach the wire"
        );
        assert_eq!(
            content[2],
            json!({"type": "input_text", "text": "after"}),
            "text after the image keeps its position"
        );
    }

    #[test]
    fn grok_converts_a_static_gif_into_a_png_preserving_every_pixel() {
        // A relabel, a flatten-onto-white, or a premultiply all pass a MIME
        // assertion and fail here — which is why this reads pixels.
        let url = single_image_url("image/gif", GIF_B64, Grok);
        assert!(
            !url.contains(GIF_B64),
            "the gif bytes are converted, never relabelled png"
        );
        let png = png_from_data_url(&url);
        assert_eq!(
            png.get(..8),
            Some(b"\x89PNG\r\n\x1a\n".as_slice()),
            "the forwarded bytes carry the PNG signature"
        );
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("the conversion produces a decodable PNG")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (4, 3));
        let pixels: Vec<[u8; 4]> = decoded.pixels().map(|pixel| pixel.0).collect();
        assert_eq!(
            pixels,
            GIF_RGBA_PIXELS.to_vec(),
            "every colour and the transparent sample survive the round trip"
        );
    }

    #[test]
    fn grok_converts_a_gif_nested_in_a_tool_result_in_place() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1", "content": [
                {"type": "text", "text": "screenshot:"},
                image_block("image/gif", GIF_B64),
            ]},
        ]}]});
        let output = &build(&body, Grok)["input"][0]["output"];
        assert_eq!(
            output[0],
            json!({"type": "input_text", "text": "screenshot:"}),
            "nested ordering survives the conversion"
        );
        assert_eq!(output[1]["type"], "input_image");
        let url = output[1]["image_url"].as_str().expect("image_url");
        let decoded =
            image::load_from_memory_with_format(&png_from_data_url(url), image::ImageFormat::Png)
                .expect("nested conversion produces a decodable PNG")
                .to_rgba8();
        assert_eq!(decoded.dimensions(), (4, 3), "nested gif is re-encoded too");
    }

    #[test]
    fn an_animated_gif_is_refused_on_grok_rather_than_losing_its_frames() {
        let body = json!({"messages": [{"role": "user", "content": [
            image_block("image/gif", GIF_ANIMATED_B64),
        ]}]});
        let message = reject(&body, Grok);
        assert!(
            message.starts_with("messages[0].content[0].source.data:")
                && message.contains("animated"),
            "a dropped frame must be an error, not a silent still: {message:?}"
        );
        assert!(
            !message.contains(&GIF_ANIMATED_B64[..24]),
            "the payload must never appear in the error: {message:?}"
        );
        // WHY it has to be an error: the decoder answers these bytes with a
        // single composited 2×2 frame and no complaint, so a converter that
        // only checked "does it decode?" would forward frame 0 as if it were
        // the image the user sent.
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(GIF_ANIMATED_B64)
            .expect("fixture base64");
        let mut frame = vec![0u8; 2 * 2 * 4];
        GifDecoder::new(Cursor::new(bytes.as_slice()))
            .expect("fixture decodes")
            .read_image(&mut frame)
            .expect("…and it decodes to one frame-sized buffer, which is the trap");
        // Codex never reaches the frame question: it forwards the animation
        // whole, which is the honest outcome when the gateway accepts GIF.
        assert_eq!(
            single_image_url("image/gif", GIF_ANIMATED_B64, Codex),
            format!("data:image/gif;base64,{GIF_ANIMATED_B64}"),
            "an animated gif keeps all its frames on the flavor that takes one"
        );
    }

    #[test]
    fn the_frame_walk_counts_what_the_container_declares() {
        // The animation refusal above rests entirely on this walk, because
        // `image` will not answer the question. Both fixtures are real GIFs
        // written by Pillow, and a truncated one must be `None` (unknowable)
        // rather than an under-count that would look static.
        let decode = |data: &str| {
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .expect("fixture base64")
        };
        let still = decode(GIF_B64);
        let animated = decode(GIF_ANIMATED_B64);
        assert_eq!(gif_frame_count(&still), Some(1));
        assert_eq!(gif_frame_count(&animated), Some(2));
        assert_eq!(
            gif_frame_count(&animated[..animated.len() / 2]),
            None,
            "a sub-block running past the end could have hidden more frames"
        );
        assert_eq!(gif_frame_count(b"not a gif at all"), None);
        assert_eq!(gif_frame_count(&[]), None);
    }

    #[test]
    fn unsupported_media_types_name_the_flavor_and_what_it_accepts() {
        let body = json!({"messages": [{"role": "user", "content": [
            image_block("image/bmp", PNG_B64),
        ]}]});
        assert_eq!(
            reject(&body, Codex),
            "messages[0].content[0].source.media_type: unsupported image media type \
             `image/bmp` (codex accepts png, jpeg, webp, gif)"
        );
        assert_eq!(
            reject(&body, Grok),
            "messages[0].content[0].source.media_type: unsupported image media type \
             `image/bmp` (grok accepts png, jpeg, webp, gif)",
            "grok's list includes the gif it takes only via the conversion"
        );
        // Nested in a tool_result, likewise.
        let nested = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1", "content": [
                image_block("image/bmp", PNG_B64),
            ]},
        ]}]});
        assert!(reject(&nested, Grok).contains("unsupported image media type `image/bmp`"));
    }

    #[test]
    fn a_gif_declaring_huge_dimensions_is_refused_before_the_frame_is_allocated() {
        // 99 bytes in, 16 GiB of RGBA declared. The logical screen descriptor
        // is what `GifDecoder::dimensions()` reports and what sizes the pixel
        // buffer, so the 20 MiB compressed cap sees none of this. The refusal
        // must name the DIMENSIONS ("needs … to decode"), not report a failed
        // read — a "not decodable" here would mean we allocated first.
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(GIF_B64)
            .expect("fixture base64");
        bytes[6..10].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        let bomb = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let body = json!({"messages": [{"role": "user", "content": [
            image_block("image/gif", &bomb),
        ]}]});
        let message = reject(&body, Grok);
        assert!(
            message.starts_with("messages[0].content[0].source:")
                && message.contains("65535×65535")
                && message.contains("to decode"),
            "the budget refusal names the dimensions, not the payload: {message:?}"
        );
    }

    #[test]
    fn a_still_gif_above_the_gif_crates_default_limit_still_converts_under_our_budget() {
        // 4000×4000 RGBA is 64 MB — over the `gif` crate's 50 MB per-frame
        // default (`reader/mod.rs:125`) and under [`MAX_DECODED_IMAGE_BYTES`].
        // This pins that the crate's default cannot pre-empt our budget: it is
        // not consulted on `read_image`'s caller-owned-slice path, so the only
        // limit that decides this image is ours, and it says yes.
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(GIF_B64)
            .expect("fixture base64");
        bytes[6..10].copy_from_slice(&[0xA0, 0x0F, 0xA0, 0x0F]);
        let big = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let url = single_image_url("image/gif", &big, Grok);
        assert!(
            url.starts_with("data:image/png;base64,"),
            "a 64 MB frame converts: {}",
            &url[..url.len().min(40)]
        );
        assert!(
            !png_from_data_url(&url).is_empty(),
            "the converted PNG carries bytes"
        );
    }

    #[test]
    fn a_gif_just_over_our_decode_budget_is_refused_by_its_dimensions() {
        // The other side of the same seam: 6000×5600 RGBA is 134,400,000 bytes,
        // just over the 128 MiB budget. The refusal must be our typed 400
        // naming the dimensions — a "not decodable" here would mean a decoder
        // answered a size question we own.
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(GIF_B64)
            .expect("fixture base64");
        bytes[6..10].copy_from_slice(&[0x70, 0x17, 0xE0, 0x15]);
        let bomb = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let body = json!({"messages": [{"role": "user", "content": [
            image_block("image/gif", &bomb),
        ]}]});
        let message = reject(&body, Grok);
        assert!(
            message.starts_with("messages[0].content[0].source:")
                && message.contains("6000×5600")
                && message.contains("to decode"),
            "the budget refusal names the dimensions: {message:?}"
        );
        assert!(
            !message.contains("not a decodable GIF image"),
            "the payload is not blamed for our budget: {message:?}"
        );
    }

    #[test]
    fn corrupt_gif_is_refused_with_a_field_path_and_no_payload() {
        // Valid base64, truncated GIF: the header parses far enough to look
        // like an image and the pixel data is gone.
        let full = base64::engine::general_purpose::STANDARD
            .decode(GIF_B64)
            .expect("fixture base64");
        let truncated = base64::engine::general_purpose::STANDARD.encode(&full[..full.len() / 2]);
        let body = json!({"messages": [{"role": "user", "content": [
            image_block("image/gif", &truncated),
        ]}]});
        let message = reject(&body, Grok);
        assert!(
            message.starts_with("messages[0].content[0].source.data:") && message.contains("GIF"),
            "the error names the path and the format: {message:?}"
        );
        assert!(
            !message.contains(&truncated[..16]),
            "a corrupt payload must not be echoed into a log: {message:?}"
        );
    }

    #[test]
    fn a_png_over_the_output_cap_aborts_the_encode() {
        // The budget is a parameter precisely so the cap can be proven on a
        // 4×3 image instead of a 20 MiB fixture: 16 bytes cannot even hold a
        // PNG header, so the writer refuses mid-encode.
        let gif = base64::engine::general_purpose::STANDARD
            .decode(GIF_B64)
            .expect("fixture base64");
        let err = gif_to_png("messages[0].content[0]", &gif, 16, MAX_DECODED_IMAGE_BYTES)
            .expect_err("a 16-byte cap cannot hold a PNG");
        let ProviderError::InvalidRequest(message) = err else {
            panic!("expected InvalidRequest");
        };
        assert!(
            message.contains("after the GIF→PNG conversion"),
            "the cap that failed is named: {message:?}"
        );
        // …and the same image passes with the real cap.
        assert!(
            gif_to_png(
                "messages[0].content[0]",
                &gif,
                MAX_IMAGE_BYTES,
                MAX_DECODED_IMAGE_BYTES
            )
            .is_ok(),
            "the 4×3 fixture is nowhere near the 20 MiB cap"
        );
    }

    #[test]
    fn a_frame_over_the_decode_budget_is_refused_by_the_budget_argument() {
        // Same seam from the other side: the 4×3 fixture needs 48 bytes, so a
        // 32-byte budget must refuse it before allocating.
        let gif = base64::engine::general_purpose::STANDARD
            .decode(GIF_B64)
            .expect("fixture base64");
        let err = gif_to_png("messages[0].content[0]", &gif, MAX_IMAGE_BYTES, 32)
            .expect_err("48 bytes of frame do not fit a 32-byte budget");
        let ProviderError::InvalidRequest(message) = err else {
            panic!("expected InvalidRequest");
        };
        assert!(
            message.contains("4×3") && message.contains("to decode"),
            "{message:?}"
        );
    }

    #[test]
    fn count_mode_still_refuses_a_gif_before_converting_it() {
        // Counting has no honest image estimate, converted or not — and the
        // refusal must come BEFORE the decode, so a count request can never be
        // turned into image work.
        let body = json!({"messages": [{"role": "user", "content": [
            image_block("image/gif", GIF_B64),
        ]}]});
        for flavor in [Codex, Grok] {
            let err = validate_request(&body, flavor, true).expect_err("count rejects images");
            let ProviderError::InvalidRequest(message) = err else {
                panic!("expected InvalidRequest");
            };
            assert!(
                message.contains("token estimate"),
                "{flavor:?}: {message:?}"
            );
        }
    }

    #[test]
    fn text_only_tool_result_keeps_the_plain_string_output() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1",
             "content": [{"type": "text", "text": "22C"}]},
        ]}]});
        assert_eq!(build(&body, Codex)["input"][0]["output"], "22C");
    }

    #[test]
    fn remote_url_images_are_refused_rather_than_fetched() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "url", "url": "https://x.example/a.png"}},
        ]}]});
        let message = reject(&body, Codex);
        assert!(
            message.starts_with("messages[0].content[0].source.type:")
                && message.contains("base64"),
            "the error names the path and the remedy: {message:?}"
        );
    }

    #[test]
    fn images_outside_user_messages_are_refused() {
        let body = json!({"messages": [{"role": "assistant", "content": [
            image_block("image/png", PNG_B64),
        ]}]});
        assert!(reject(&body, Codex).contains("`user`"));
    }

    #[test]
    fn malformed_or_unsupported_images_are_refused_not_dropped() {
        let cases = [
            (image_block("image/bmp", PNG_B64), "media_type"),
            (image_block("image/png", "not base64!!"), "data"),
            (json!({"type": "image"}), "source"),
        ];
        for (block, expected) in cases {
            let body = json!({"messages": [{"role": "user", "content": [block.clone()]}]});
            let message = reject(&body, Codex);
            assert!(
                message.contains(expected),
                "{block} should be refused on {expected}: {message:?}"
            );
        }
    }

    #[test]
    fn oversized_images_are_refused_by_decoded_size() {
        // 4 base64 chars = 3 bytes; one char past the cap is enough.
        let data = "A".repeat((MAX_IMAGE_BYTES / 3 + 1) * 4);
        let body = json!({"messages": [{"role": "user", "content": [
            image_block("image/png", &data),
        ]}]});
        let message = reject(&body, Codex);
        assert!(message.contains("20 MiB"), "{message:?}");
        assert!(
            !message.contains("AAAA"),
            "the payload must never appear in the error: {}",
            &message[..message.len().min(120)]
        );
    }

    #[test]
    fn unknown_content_blocks_are_refused_not_dropped() {
        for block_type in ["document", "video", "server_tool_use"] {
            let body = json!({"messages": [{"role": "user", "content": [
                {"type": block_type, "source": {"type": "base64", "data": "x"}},
            ]}]});
            let message = reject(&body, Codex);
            assert!(
                message.contains(block_type) && message.contains("messages[0].content[0].type"),
                "{block_type} must be a typed error: {message:?}"
            );
        }
    }

    fn audio_block(media_type: &str, data: &str) -> Value {
        json!({"type": "audio", "source": {
            "type": "base64", "media_type": media_type, "data": data}})
    }

    fn astra_plan() -> RequestPlan<'static> {
        RequestPlan {
            upstream_model: "gpt-6.3-astra",
            effort: None,
            priority_tier: false,
        }
    }

    fn reject_with(body: &Value, plan: &RequestPlan<'_>, flavor: ResponsesFlavor) -> String {
        match build_responses_body(body, plan, flavor) {
            Err(ProviderError::InvalidRequest(message)) => message,
            Err(other) => panic!("expected InvalidRequest, got {other:?}"),
            Ok((upstream, _)) => panic!("expected InvalidRequest, got body {upstream}"),
        }
    }

    /// `.prd/29` G2: an audio block becomes `input_audio` with a data URL in
    /// Codex's canonical MIME type, in place among the text parts.
    #[test]
    fn audio_block_becomes_input_audio_for_an_audio_model() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "What is the secret word?"},
            audio_block("audio/x-wav", "UklGRg=="),
        ]}]});
        let upstream = build_responses_body(&body, &astra_plan(), Codex)
            .expect("build")
            .0;
        assert_eq!(
            upstream["input"][0]["content"],
            json!([
                {"type": "input_text", "text": "What is the secret word?"},
                {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="},
            ])
        );
    }

    /// G3 backstop: the model sent upstream decides, whatever the entry let in.
    #[test]
    fn audio_to_a_codex_model_without_audio_is_refused() {
        let body = json!({"messages": [{"role": "user", "content": [
            audio_block("audio/wav", "UklGRg=="),
        ]}]});
        let message = reject(&body, Codex);
        assert!(
            message.contains("`test-model` does not take audio input"),
            "{message}"
        );
    }

    #[test]
    fn audio_is_refused_on_grok_on_count_tokens_and_off_user_messages() {
        let body = json!({"messages": [{"role": "user", "content": [
            audio_block("audio/wav", "UklGRg=="),
        ]}]});
        assert!(reject_with(&body, &astra_plan(), Grok).contains("grok does not take audio input"));
        let counted = match validate_request(&body, Codex, true) {
            Err(ProviderError::InvalidRequest(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        };
        assert!(counted.contains("count_tokens"), "{counted}");
        let assistant = json!({"messages": [{"role": "assistant", "content": [
            audio_block("audio/wav", "UklGRg=="),
        ]}]});
        assert!(reject_with(&assistant, &astra_plan(), Codex).contains("only supported on `user`"));
    }

    #[test]
    fn audio_format_size_and_source_are_checked() {
        let flac = json!({"messages": [{"role": "user", "content": [
            audio_block("audio/flac", "ZkxhQw=="),
        ]}]});
        let message = reject_with(&flac, &astra_plan(), Codex);
        assert!(
            message.contains("audio/flac") && message.contains("wav, mp3, m4a, webm, or ogg"),
            "{message}"
        );

        let url = json!({"messages": [{"role": "user", "content": [
            {"type": "audio", "source": {"type": "url", "url": "https://example.com/a.wav"}},
        ]}]});
        assert!(reject_with(&url, &astra_plan(), Codex).contains("`base64` source"));
    }

    #[test]
    fn tool_use_input_is_serialized_verbatim_and_never_walked_as_content() {
        // A tool's own arguments may legitimately contain keys that LOOK like
        // Anthropic content blocks; they are payload, not structure.
        let body = json!({"messages": [{"role": "assistant", "content": [
            {"type": "tool_use", "id": "call_1", "name": "render",
             "input": {"type": "image", "source": {"type": "url"}, "blocks": [{"type": "document"}]}},
        ]}]});
        let upstream = build(&body, Codex);
        let arguments: Value = serde_json::from_str(
            upstream["input"][0]["arguments"]
                .as_str()
                .expect("arguments"),
        )
        .expect("arguments json");
        assert_eq!(arguments["source"]["type"], "url");
        assert_eq!(arguments["blocks"][0]["type"], "document");
    }

    /// Claude Code's tool search: `Go.`, then a search that loads CronList, a
    /// call to it, and a second search that names it again next to TaskStop.
    /// Each entry adds one request's worth of messages.
    fn tool_search_turns() -> [Vec<Value>; 4] {
        let search = |id: &str| json!({"type": "tool_use", "id": id, "name": "ToolSearch", "input": {"query": "q"}});
        let found = |id: &str, names: &[&str]| {
            let names: Vec<Value> = names
                .iter()
                .map(|name| json!({"type": "tool_reference", "tool_name": name}))
                .collect();
            json!({"type": "tool_result", "tool_use_id": id, "content": names})
        };
        let listed = json!({"type": "tool_result", "tool_use_id": "c2", "content": "No jobs."});
        let thought = |sealed: &str| json!({"type": "thinking", "thinking": "", "signature": reasoning_signature(Codex, sealed)});
        [
            vec![json!({"role": "user", "content": "Go."})],
            vec![
                json!({"role": "assistant", "content": [thought("r1"), search("c1")]}),
                json!({"role": "user", "content": [found("c1", &["CronList"])]}),
            ],
            vec![
                json!({"role": "assistant", "content": [thought("r2"),
                    {"type": "tool_use", "id": "c2", "name": "CronList", "input": {}}, search("c3")]}),
                json!({"role": "user", "content": [
                    found("c3", &["CronList", "TaskStop"]), listed, {"type": "text", "text": "note"}]}),
            ],
            vec![json!({"role": "assistant", "content": "done"})],
        ]
    }

    /// The tools Claude Code sends with the first `turns` of them: a deferred
    /// tool is in the list from the request that names it on.
    fn tool_search_request(turns: usize) -> Value {
        let tool = |name: &str| json!({"name": name, "description": format!("{name}."), "input_schema": {"type": "object"}});
        let deferred = |name: &str| {
            let mut tool = tool(name);
            tool["defer_loading"] = json!(true);
            tool
        };
        let mut tools = vec![tool("Bash")];
        if turns > 1 {
            tools.push(deferred("CronList"));
        }
        if turns > 2 {
            tools.push(deferred("TaskStop"));
        }
        tools.extend([tool("ToolSearch"), deferred("DeferredToolPlaceholder")]);
        let messages: Vec<Value> = tool_search_turns()[..turns].concat();
        json!({"tools": tools, "messages": messages})
    }

    fn names(tools: &Value) -> Vec<&str> {
        let tools = tools.as_array().into_iter().flatten();
        tools.filter_map(|tool| tool["name"].as_str()).collect()
    }

    /// Codex keeps its reasoning and its cache only while the start of the
    /// prompt stays the same, so a loaded tool goes where it was loaded and
    /// every request begins with the one before it.
    #[test]
    fn a_deferred_tool_enters_a_codex_conversation_where_it_was_loaded() {
        let requests = [1, 2, 3, 4].map(|turns| build(&tool_search_request(turns), Codex));
        for pair in requests.windows(2) {
            let (before, after) = (&pair[0], &pair[1]);
            assert_eq!(before["tools"], after["tools"]);
            let (before, after) = (&before["input"], &after["input"]);
            let (before, after) = (before.as_array().unwrap(), after.as_array().unwrap());
            assert_eq!(&after[..before.len()], &before[..]);
        }
        let last = &requests[3];
        assert_eq!(names(&last["tools"]), ["Bash", "ToolSearch"]);
        let input = last["input"].as_array().unwrap();
        let shape: Vec<&str> = input.iter().filter_map(|i| i["type"].as_str()).collect();
        assert_eq!(
            shape,
            [
                "message",
                "reasoning",
                "function_call",
                "function_call_output",
                "additional_tools",
                "reasoning",
                "function_call",
                "function_call",
                // Results of parallel calls stay together.
                "function_call_output",
                "function_call_output",
                "additional_tools",
                "message",
                "message",
            ]
        );
        assert_eq!(input[1]["encrypted_content"], "r1");
        assert_eq!(input[5]["encrypted_content"], "r2");
        assert_eq!(input[3]["output"], "Loaded: CronList");
        let definition = json!({"type": "function", "name": "CronList", "description": "CronList.",
            "parameters": {"type": "object"}, "strict": false});
        assert_eq!(
            input[4],
            json!({"type": "additional_tools", "role": "developer", "tools": [definition]})
        );
        assert_eq!(input[8]["output"], "Loaded: CronList\nLoaded: TaskStop");
        assert_eq!(names(&input[10]["tools"]), ["TaskStop"], "each tool once");
        assert_eq!(input[11]["role"], "user");
    }

    /// Grok has no such item, so a loaded tool joins the end of `tools`.
    #[test]
    fn a_deferred_tool_joins_groks_tools_once_it_is_loaded() {
        for (turns, tools) in [
            (1, &["Bash", "ToolSearch"][..]),
            (2, &["Bash", "ToolSearch", "CronList"]),
            (4, &["Bash", "ToolSearch", "CronList", "TaskStop"]),
        ] {
            let upstream = build(&tool_search_request(turns), Grok);
            assert_eq!(names(&upstream["tools"]), tools);
            let input = upstream["input"].as_array().unwrap();
            assert!(input.iter().all(|item| item["type"] != "additional_tools"));
        }
    }

    /// A client can leave the search to Anthropic's servers instead.
    #[test]
    fn deferred_tools_are_all_sent_when_only_anthropic_could_search_them() {
        for flavor in [Codex, Grok] {
            let mut body = tool_search_request(1);
            let search = json!({"type": "tool_search_tool_regex_20251119", "name": "tool_search_tool_regex"});
            body["tools"][1] = search;
            // The deferred one comes first in the request, and last in what is sent.
            body["tools"].as_array_mut().unwrap().rotate_right(1);
            let sent = names(&build(&body, flavor)["tools"]).join(" ");
            assert_eq!(sent, "Bash DeferredToolPlaceholder");
        }
    }

    /// Several tools of one name: each reference loads the next one, and what was
    /// ready from the start stays callable.
    #[test]
    fn no_tool_of_a_name_is_dropped() {
        let tool = |what: &str, deferred: bool| json!({"name": "f", "description": what, "defer_loading": deferred});
        let twice = json!([{"type": "tool_reference", "tool_name": "f"}, {"type": "tool_reference", "tool_name": "f"}]);
        let mut body = json!({
            "tools": [tool("ready", false), tool("first", true), tool("second", true)],
            "tool_choice": {"type": "tool", "name": "f"},
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c", "name": "f", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c", "content": twice}]},
            ],
        });
        let upstream = build(&body, Codex);
        assert_eq!(upstream["tools"][0]["description"], "ready");
        let loaded = &upstream["input"][2]["tools"];
        assert_eq!(loaded[0]["description"], "first");
        assert_eq!(loaded[1]["description"], "second");
        body["messages"][1]["content"][0]["content"] = json!("nothing");
        build(&body, Codex);
    }

    /// A client can send thousands of tools and name them all again. A search
    /// through a list for each name took a minute here.
    #[test]
    fn thousands_of_tools_are_found_by_name() {
        const MANY: usize = 40_000;
        let name = |i: usize| format!("tool-{i}");
        let tools: Vec<Value> = (0..MANY)
            .map(|i| json!({"name": name(i), "defer_loading": i % 2 == 0}))
            .collect();
        let found: Vec<Value> = (0..MANY)
            .rev()
            .map(|i| json!({"type": "tool_reference", "tool_name": name(i)}))
            .collect();
        let body = json!({"tools": tools, "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "c", "name": name(1), "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c", "content": found}]},
        ]});
        let start = std::time::Instant::now();
        let upstream = build(&body, Codex);
        assert!(start.elapsed().as_secs() < 8);
        let ready: Vec<String> = (1..MANY).step_by(2).map(name).collect();
        assert!(names(&upstream["tools"]) == ready);
        let loaded: Vec<String> = (0..MANY).step_by(2).rev().map(name).collect();
        assert!(names(&upstream["input"][2]["tools"]) == loaded);
    }

    #[test]
    fn a_deferred_tool_is_callable_and_counted_from_its_load_on() {
        for flavor in [Codex, Grok] {
            let choose = |turns: usize| {
                let mut body = tool_search_request(turns);
                body["tool_choice"] = json!({"type": "tool", "name": "CronList"});
                body
            };
            build(&choose(2), flavor);
            let mut early = choose(2);
            early["messages"] = json!(tool_search_turns()[0]);
            assert!(reject(&early, flavor).contains("tool_choice.name"));

            let count = |body: &Value| prepare_count(body, flavor).expect("count").1.estimate();
            let (body, mut unnamed) = (tool_search_request(2), tool_search_request(2));
            unnamed["tools"][1]["description"] = json!("");
            assert!(count(&body) > count(&unnamed), "the loaded one counts");
            let mut waiting = tool_search_request(1);
            waiting["tools"][2]["description"] = json!("long ".repeat(500));
            assert_eq!(count(&tool_search_request(1)), count(&waiting));

            for (change, path) in [
                (
                    json!("Unknown"),
                    "messages[2].content[0].content[0].tool_name",
                ),
                (json!(null), "messages[2].content[0].content[0].tool_name"),
            ] {
                let mut body = tool_search_request(2);
                body["messages"][2]["content"][0]["content"][0]["tool_name"] = change;
                let message = reject(&body, flavor);
                assert!(message.contains(path), "{message}");
            }
            let mut body = tool_search_request(2);
            body["tools"][1]["defer_loading"] = json!("yes");
            assert!(reject(&body, flavor).contains("tools[1].defer_loading"));
        }
    }

    #[test]
    fn tool_blocks_require_their_identifiers() {
        let missing_id = json!({"messages": [{"role": "assistant", "content": [
            {"type": "tool_use", "name": "x", "input": {}},
        ]}]});
        assert!(reject(&missing_id, Codex).contains("content[0].id"));
        let missing_call = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "content": "42"},
        ]}]});
        assert!(reject(&missing_call, Codex).contains("tool_use_id"));
    }

    #[test]
    fn malformed_tool_use_input_is_refused_while_an_absent_one_stays_no_arg() {
        for bad in [json!(null), json!("{}"), json!([1, 2])] {
            let body = json!({"messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "c1", "name": "now", "input": bad},
            ]}]});
            assert!(
                reject(&body, Codex).starts_with("messages[0].content[0].input:"),
                "{bad} must be refused, never stringified into the arguments"
            );
        }
        // Backwards compatible: an ABSENT `input` is a genuine no-arg call.
        let absent = json!({"messages": [{"role": "assistant", "content": [
            {"type": "tool_use", "id": "c1", "name": "now"},
        ]}]});
        assert_eq!(build(&absent, Codex)["input"][0]["arguments"], "{}");
    }

    #[test]
    fn unknown_roles_are_refused_instead_of_being_rewritten_to_user() {
        let body = json!({"messages": [{"role": "tool", "content": "42"}]});
        let message = reject(&body, Codex);
        assert!(
            message.starts_with("messages[0].role:") && message.contains("tool"),
            "a rewritten speaker is a silent semantic change: {message:?}"
        );
        // The four roles llmux does carry still work.
        for role in ["user", "assistant", "developer"] {
            let body = json!({"messages": [{"role": role, "content": "hi"}]});
            assert_eq!(build(&body, Codex)["input"][0]["role"], role);
        }
        let system = json!({"messages": [{"role": "system", "content": "note"}]});
        let upstream = build(&system, Codex);
        assert_eq!(upstream["instructions"], "");
        assert_eq!(upstream["input"][0]["role"], "developer");
        assert_eq!(upstream["input"][0]["content"][0]["text"], "note");
    }

    #[test]
    fn failed_tool_results_never_read_as_success() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1", "is_error": true,
             "content": "ENOENT: /etc/nope"},
        ]}]});
        let output = build(&body, Codex)["input"][0]["output"]
            .as_str()
            .expect("string output")
            .to_string();
        assert!(
            output.starts_with(TOOL_RESULT_ERROR_MARKER),
            "the failure is explicit in the text: {output:?}"
        );
        assert!(output.contains("ENOENT: /etc/nope"), "{output:?}");
    }

    #[test]
    fn coding_controls_preserve_explicit_schemas_without_rewriting_optional_tools() {
        let schema = json!({"type":"object","properties":{"value":{"type":"string"},
            "note":{"type":"string"}}, "required":["value"]});
        let mut body = json!({"messages":[], "output_config":{"format":{"type":"json_schema","schema":schema}},
            "tools":[{"name":"lookup","input_schema":schema,"strict":true},
                     {"name":"optional","input_schema":{"type":"object","properties":{"q":{"type":"string"}}}}]});
        for flavor in [Codex, Grok] {
            let wire = build(&body, flavor);
            assert_eq!(
                wire["text"]["format"],
                json!({"type":"json_schema","name":"response","schema":schema,"strict":true})
            );
            assert_eq!(wire["tools"][0]["strict"], true);
            assert_eq!(wire["tools"][1]["strict"], false);
            assert_eq!(
                wire["tools"][1]["parameters"],
                body["tools"][1]["input_schema"]
            );
            assert!(report(&body, flavor).is_empty());
        }
        body["output_config"]["format"] = json!({"type":"json_schema","name":"report","strict":false,"description":"Result","schema":schema});
        assert_eq!(
            build(&body, Grok)["text"]["format"],
            body["output_config"]["format"]
        );
        body["output_config"] = json!({"effort":"high"});
        assert!(build(&body, Codex).get("text").is_none());
    }

    #[test]
    fn coding_controls_reject_malformed_shapes_in_validation_and_assembly() {
        for (body, path) in [
            (
                json!({"messages":[],"tools":[{"name":"read","strict":"yes"}]}),
                "tools[0].strict",
            ),
            (
                json!({"messages":[],"output_config":{"format":{"type":"text"}}}),
                "output_config.format",
            ),
            (
                json!({"messages":[],"output_config":{"format":{"type":"json_schema","schema":[]}}}),
                "output_config.format.schema",
            ),
            (
                json!({"messages":[],"output_config":{"format":{"type":"json_schema","name":"bad name","schema":{}}}}),
                "output_config.format.name",
            ),
        ] {
            for flavor in [Codex, Grok] {
                assert!(validate_request(&body, flavor, false).is_err());
                assert!(reject(&body, flavor).contains(path));
            }
        }
    }

    #[test]
    fn coding_controls_replay_only_matching_assistant_phases_without_merging_them() {
        let body = json!({"messages":[
            {"role":"user","content":[{"type":"text","text":"question","llmux_phase":"codex:commentary"}]},
            {"role":"assistant","content":[
                {"type":"text","text":"first","llmux_phase":"codex:commentary"},
                {"type":"text","text":"second","llmux_phase":"codex:partial_answer"},
                {"type":"text","text":"third","llmux_phase":"codex:final_answer"},
                {"type":"tool_use","name":"Read","id":"call_1","input":{}},
                {"type":"text","text":"unknown","llmux_phase":"codex:invented"}
            ]}
        ]});
        let wire = build(&body, Codex);
        let items = &wire["input"];
        assert!(items[0].get("phase").is_none());
        assert_eq!(items[1]["phase"], "commentary");
        assert_eq!(items[2]["phase"], "partial_answer");
        assert_eq!(items[3]["phase"], "final_answer");
        assert_eq!(items[4]["type"], "function_call");
        assert!(items[5].get("phase").is_none());
        assert!(!wire.to_string().contains("llmux_phase"));
        let foreign = build(&body, Grok);
        assert!(foreign["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v.get("phase").is_none()));
    }

    // ---- R2: tool_choice ----

    fn tool_body(choice: Value) -> Value {
        json!({
            "messages": [{"role": "user", "content": "go"}],
            "tools": [{"name": "report_color", "input_schema": {"type": "object"}},
                      {"name": "other", "input_schema": {"type": "object"}}],
            "tool_choice": choice,
        })
    }

    #[test]
    fn tool_choice_modes_map_to_the_responses_vocabulary() {
        for (anthropic, expected) in [
            (json!({"type": "auto"}), json!("auto")),
            (json!({"type": "any"}), json!("required")),
            (json!({"type": "none"}), json!("none")),
            (
                json!({"type": "tool", "name": "report_color"}),
                json!({"type": "function", "name": "report_color"}),
            ),
        ] {
            for flavor in [Codex, Grok] {
                let upstream = build(&tool_body(anthropic.clone()), flavor);
                assert_eq!(
                    upstream["tool_choice"], expected,
                    "{anthropic} under {flavor:?}"
                );
            }
        }
    }

    #[test]
    fn tool_choice_is_validated_instead_of_falling_back_to_auto() {
        let cases = [
            (tool_body(json!({"type": "tool", "name": "ghost"})), "ghost"),
            (tool_body(json!({"type": "mystery"})), "mystery"),
            (tool_body(json!("auto")), "tool_choice"),
            (
                json!({"messages": [{"role": "user", "content": "go"}],
                       "tool_choice": {"type": "any"}}),
                "requires a non-empty `tools`",
            ),
        ];
        for (body, expected) in cases {
            let message = reject(&body, Codex);
            assert!(message.contains(expected), "{expected} — got {message:?}");
        }
    }

    #[test]
    fn disable_parallel_tool_use_inverts_the_parallel_flag() {
        let on = build(&tool_body(json!({"type": "auto"})), Codex);
        assert_eq!(on["parallel_tool_calls"], true, "default stays parallel");
        let off = build(
            &tool_body(json!({"type": "auto", "disable_parallel_tool_use": true})),
            Codex,
        );
        assert_eq!(off["parallel_tool_calls"], false);
    }

    #[test]
    fn tool_less_requests_omit_the_whole_tool_trio() {
        // xAI rejects a `tool_choice` with no tools, and `auto`/`none` are
        // semantically vacuous there — so the trio goes together on BOTH
        // flavors rather than shipping an unmeasured `tools: []`.
        let body = json!({"messages": [{"role": "user", "content": "hi"}],
                          "tool_choice": {"type": "auto"}});
        for flavor in [Codex, Grok] {
            let upstream = build(&body, flavor);
            for field in ["tools", "tool_choice", "parallel_tool_calls"] {
                assert!(
                    upstream.get(field).is_none(),
                    "{field} must be absent under {flavor:?}: {upstream}"
                );
            }
        }
    }

    #[test]
    fn nameless_tools_are_refused_not_dropped() {
        let body = json!({"messages": [{"role": "user", "content": "hi"}],
                          "tools": [{"type": "web_search_20250305"}]});
        assert!(reject(&body, Codex).contains("tools[0].name"));
    }

    /// Claude Code searches the web with this tool. As a function it came back as
    /// a call that nobody runs, and the search ended without a result.
    #[test]
    fn a_web_search_runs_on_the_servers_of_the_backend() {
        let search = |mut tool: Value| {
            tool["type"] = json!("web_search_20250305");
            tool["name"] = json!("web_search");
            json!({"messages": [{"role": "user", "content": "hi"}], "tools": [tool]})
        };
        let place = json!({"type": "approximate", "country": "KR"});
        let warned = ["web_search.blocked_domains"];
        for (flavor, blocked, asked, unproven) in [
            (Codex, "blocked_domains", 2, &warned[..]),
            (Grok, "excluded_domains", 1, &[]),
        ] {
            let body = search(json!({"max_uses": 8, "user_location": null}));
            let upstream = build(&body, flavor);
            assert_eq!(upstream["tools"], json!([{"type": "web_search"}]));
            let include = [
                "reasoning.encrypted_content",
                "web_search_call.action.sources",
            ];
            assert_eq!(upstream["include"], json!(include[..asked]));
            assert_eq!(
                report(&body, flavor).omitted_fields,
                ["web_search.max_uses"]
            );

            let only = json!({"allowed_domains": ["a.example"]});
            let mut body = search(only.clone());
            body["tools"][0]["user_location"] = place.clone();
            let sent = json!({"type": "web_search", "filters": only, "user_location": place});
            assert_eq!(build(&body, flavor)["tools"][0], sent);
            assert!(report(&body, flavor).is_empty());
            let body = search(json!({"blocked_domains": ["b.example"]}));
            let filters = &build(&body, flavor)["tools"][0]["filters"];
            assert_eq!(filters, &json!({blocked: ["b.example"]}));
            let report = report(&body, flavor);
            assert_eq!(report.omitted_fields, [""; 0]);
            assert_eq!(report.warnings, unproven);
        }
    }

    /// "Required" alone would let the model call another tool instead.
    #[test]
    fn a_forced_web_search_is_the_only_tool() {
        for flavor in [Codex, Grok] {
            // `CronList` is loaded on the way.
            let mut body = tool_search_request(2);
            let search = json!({"type": "web_search_20250305", "name": "web_search"});
            body["tools"].as_array_mut().unwrap().push(search);
            let mut free = build(&body, flavor);
            assert!(free["tools"].as_array().unwrap().len() > 1);
            body["tool_choice"] = json!({"type": "tool", "name": "web_search"});
            let forced = build(&body, flavor);
            assert_eq!(forced["tool_choice"], "required");
            assert_eq!(forced["tools"], json!([{"type": "web_search"}]));
            let input = free["input"].as_array_mut().unwrap();
            let all = input.len();
            input.retain(|item| item["type"] != "additional_tools");
            assert_eq!(input.len() < all, flavor == Codex);
            assert_eq!(forced["input"], free["input"]);
            // The client's own tool of that name stays a function.
            let mut own = tool_body(body["tool_choice"].take());
            let other = json!({"type": "web_search_20250305", "name": "lookup"});
            own["tools"] = json!([{"name": "web_search"}, other]);
            let choice = json!({"type": "function", "name": "web_search"});
            assert_eq!(build(&own, flavor)["tool_choice"], choice);
        }
    }

    #[test]
    fn a_tool_that_only_anthropic_runs_is_left_out_and_reported() {
        let body = json!({"messages": [{"role": "user", "content": "hi"}], "tools": [
            {"type": "web_fetch_20250910", "name": "web_fetch"},
            {"type": "code_execution_20250825", "name": "code_execution"},
            {"type": "advisor_20260301", "name": "advisor"},
            {"type": "bash_20250124", "name": "bash"},
            {"type": "custom", "name": "mine"},
        ]});
        for flavor in [Codex, Grok] {
            // The client runs `bash`, although Anthropic wrote its schema.
            assert_eq!(names(&build(&body, flavor)["tools"]), ["bash", "mine"]);
            assert_eq!(report(&body, flavor).omitted_fields, ["server_tools"]);
        }
    }

    #[test]
    fn a_search_of_an_earlier_turn_is_left_out_and_reported() {
        let mut body = json!({"messages": [{"role": "user", "content": "hi"}, {"role": "assistant", "content": [
            {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "q"}},
            {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []},
            {"type": "text", "text": "Found it."},
        ]}]});
        for flavor in [Codex, Grok] {
            let input = &build(&body, flavor)["input"];
            assert_eq!(input.as_array().unwrap().len(), 2);
            assert_eq!(input[1]["content"][0]["text"], "Found it.");
            assert_eq!(
                report(&body, flavor).omitted_fields,
                ["server_tool_use", "web_search_tool_result"]
            );
        }
        body["messages"][1]["role"] = json!("user");
        assert!(reject(&body, Codex).contains("messages[1].content[0].type"));
    }

    // ---- R3: max_tokens ----

    #[test]
    fn codex_omits_max_tokens_and_reports_the_omission() {
        let body = json!({"max_tokens": 1024, "messages": [{"role": "user", "content": "hi"}]});
        let upstream = build(&body, Codex);
        assert!(
            upstream.get("max_output_tokens").is_none(),
            "the codex backend 400s on max_output_tokens"
        );
        let report = report(&body, Codex);
        assert_eq!(report.omitted_fields, vec!["max_tokens"]);
        assert_eq!(report.warnings, vec!["max_tokens"]);
    }

    #[test]
    fn grok_forwards_max_tokens_with_a_semantics_warning() {
        let body = json!({"max_tokens": 1024, "messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(build(&body, Grok)["max_output_tokens"], 1024);
        let report = report(&body, Grok);
        assert!(
            report.omitted_fields.is_empty(),
            "nothing is dropped: {report:?}"
        );
        assert_eq!(
            report.warnings,
            vec!["max_tokens_semantics"],
            "the cap is forwarded, its budget equivalence is unproven"
        );
    }

    #[test]
    fn explicit_null_max_tokens_is_refused_on_both_flavors() {
        // `"max_tokens": null` is an explicit limit that is not a positive
        // integer, so it takes the same path as `0` or `"16"`. Treating it as
        // "absent" would silently omit a field the client DID send — the exact
        // class of loss this module exists to stop.
        let body = json!({"max_tokens": null, "messages": [{"role": "user", "content": "hi"}]});
        for flavor in [Codex, Grok] {
            assert!(
                reject(&body, flavor).starts_with("max_tokens:"),
                "explicit null must be refused under {flavor:?}"
            );
            assert!(
                validate_request(&body, flavor, true).is_err(),
                "and on the count path too ({flavor:?})"
            );
        }
        // An ABSENT `max_tokens` stays legal: that is the no-cap body the
        // codex idle probe and `count_tokens` send.
        let absent = json!({"messages": [{"role": "user", "content": "hi"}]});
        for flavor in [Codex, Grok] {
            assert!(build(&absent, flavor).get("max_output_tokens").is_none());
            assert!(validate_request(&absent, flavor, true).is_ok());
        }
    }

    #[test]
    fn invalid_max_tokens_is_refused_rather_than_clamped() {
        for value in [json!(0), json!(-1), json!("16"), json!(1.5)] {
            let body = json!({"max_tokens": value,
                              "messages": [{"role": "user", "content": "hi"}]});
            assert!(
                reject(&body, Grok).starts_with("max_tokens:"),
                "{value} must be refused"
            );
        }
    }

    // ---- R4: prior thinking ----

    #[test]
    fn assistant_thinking_is_omitted_with_the_rest_of_the_turn_intact() {
        let body = json!({"messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                {"type": "text", "text": "a cat"},
                {"type": "redacted_thinking", "data": "opaque"},
            ]},
        ]});
        let upstream = build(&body, Codex);
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(input.len(), 2, "user turn + assistant text: {upstream}");
        assert_eq!(input[1]["content"][0]["text"], "a cat");
        assert_eq!(
            input[1]["content"][0]["type"], "output_text",
            "assistant text keeps the output_text part type"
        );
        let report = report(&body, Codex);
        assert_eq!(
            report.omitted_fields,
            vec!["redacted_thinking", "thinking"],
            "both kinds are named, sorted and deduped"
        );
    }

    #[test]
    fn thinking_outside_an_assistant_message_is_refused() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "thinking", "thinking": "not mine"},
        ]}]});
        assert!(reject(&body, Codex).contains("assistant"));
    }

    // ---- R7: generation controls ----

    #[test]
    fn sampling_controls_are_refused_instead_of_quietly_ignored() {
        // Neither subscription endpoint's acceptance of these is verified, and a
        // request must not run at the backend default while the client believes
        // it has set one.
        for (field, value) in [
            ("temperature", json!(0.2)),
            ("top_p", json!(0.9)),
            ("top_k", json!(40)),
        ] {
            let mut body = json!({"messages": [{"role": "user", "content": "hi"}]});
            body[field] = value;
            for flavor in [Codex, Grok] {
                let message = reject(&body, flavor);
                assert!(
                    message.starts_with(&format!("{field}:")),
                    "{field} under {flavor:?}: {message:?}"
                );
            }
            // An explicit `null` sets nothing, so it is not a refused control.
            let mut nulled = json!({"messages": [{"role": "user", "content": "hi"}]});
            nulled[field] = json!(null);
            assert!(build(&nulled, Codex).get(field).is_none());
        }
    }

    #[test]
    fn stop_sequences_are_refused_unless_vacuous() {
        let with = json!({"stop_sequences": ["\n\nHuman:"],
                          "messages": [{"role": "user", "content": "hi"}]});
        assert!(reject(&with, Codex).starts_with("stop_sequences:"));
        let malformed = json!({"stop_sequences": "\n\nHuman:",
                               "messages": [{"role": "user", "content": "hi"}]});
        assert!(reject(&malformed, Grok).starts_with("stop_sequences:"));
        // An EMPTY array asks for nothing — no reason to fail the request.
        let empty = json!({"stop_sequences": [],
                           "messages": [{"role": "user", "content": "hi"}]});
        assert!(report(&empty, Codex).is_empty());
        assert!(build(&empty, Codex).get("stop_sequences").is_none());
    }

    #[test]
    fn thinking_config_is_validated_and_reported_never_enforced() {
        for thinking in [
            json!({"type": "enabled", "budget_tokens": 16000}),
            json!({"type": "adaptive"}),
            json!({"type": "disabled"}),
        ] {
            let body = json!({"thinking": thinking,
                              "messages": [{"role": "user", "content": "hi"}]});
            for flavor in [Codex, Grok] {
                let upstream = build(&body, flavor);
                assert!(
                    upstream.get("thinking").is_none() && upstream.get("reasoning").is_none(),
                    "no fabricated budget/effort mapping: {upstream}"
                );
                assert_eq!(
                    report(&body, flavor).omitted_fields,
                    vec!["thinking_config"],
                    "{thinking} under {flavor:?} is a reported omission, not a silent one"
                );
                // Counting sends no generation control upstream, so it reports
                // no omission — but the shape is still checked.
                assert!(validate_request(&body, flavor, true)
                    .expect("count validates")
                    .is_empty());
            }
        }
    }

    #[test]
    fn malformed_thinking_config_is_refused() {
        for thinking in [
            json!({"type": "enabled"}),
            json!({"type": "enabled", "budget_tokens": 0}),
            json!({"type": "enabled", "budget_tokens": "16000"}),
            json!({"type": "sometimes"}),
            json!({}),
            json!("enabled"),
        ] {
            let body = json!({"thinking": thinking,
                              "messages": [{"role": "user", "content": "hi"}]});
            assert!(
                reject(&body, Codex).starts_with("thinking"),
                "{thinking} must be refused"
            );
            assert!(validate_request(&body, Codex, true).is_err(), "{thinking}");
        }
    }

    // ---- R5: the report itself ----

    #[test]
    fn warnings_are_the_superset_of_omissions_sorted_and_deduped() {
        let body = json!({
            "max_tokens": 64,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "one"},
                    {"type": "text", "text": "a"},
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "two"},
                    {"type": "text", "text": "b"},
                ]},
            ],
        });
        let codex = report(&body, Codex);
        assert_eq!(codex.omitted_fields, vec!["max_tokens", "thinking"]);
        assert_eq!(codex.warnings, vec!["max_tokens", "thinking"]);
        let grok = report(&body, Grok);
        assert_eq!(grok.omitted_fields, vec!["thinking"]);
        assert_eq!(grok.warnings, vec!["max_tokens_semantics", "thinking"]);
        assert!(!grok.is_empty());
        let clean = report(
            &json!({"messages": [{"role": "user", "content": "hi"}]}),
            Grok,
        );
        assert!(clean.is_empty(), "a plain text turn loses nothing");
    }

    // ---- R6: count_tokens mode ----

    #[test]
    fn count_mode_refuses_images_and_skips_inference_only_warnings() {
        let with_image = json!({"max_tokens": 32, "messages": [{"role": "user", "content": [
            image_block("image/png", PNG_B64),
        ]}]});
        let err = validate_request(&with_image, Codex, true).expect_err("count rejects images");
        let ProviderError::InvalidRequest(message) = err else {
            panic!("expected InvalidRequest");
        };
        assert!(message.contains("token estimate"), "{message:?}");

        let text_only = json!({"max_tokens": 32, "messages": [{"role": "user", "content": "hi"}]});
        for flavor in [Codex, Grok] {
            let report = validate_request(&text_only, flavor, true).expect("count validates");
            assert!(
                report.is_empty(),
                "counting sends no output budget, so no cap warning ({flavor:?}): {report:?}"
            );
        }
        assert!(
            validate_request(&json!({"model": "m"}), Codex, true).is_err(),
            "a body without messages cannot be counted"
        );
    }

    // ---- R7: preserved behavior ----

    #[test]
    fn text_and_tool_round_trip_matches_the_previous_translator() {
        let body = json!({
            "stream": true,
            "system": "be terse",
            "messages": [
                {"role": "user", "content": "weather?"},
                {"role": "system", "content": "operator note"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "checking"},
                    {"type": "tool_use", "id": "call_1", "name": "get_weather",
                     "input": {"city": "Seoul"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "22C"},
                ]},
            ],
            "tools": [{"name": "get_weather", "description": "Get weather",
                       "input_schema": {"type": "object", "properties": {}}}],
        });
        let (upstream, client_stream) = build_responses_body(&body, &PLAN, Codex).expect("build");
        assert!(client_stream);
        assert_eq!(upstream["instructions"], "be terse");
        assert_eq!(upstream["store"], false);
        assert_eq!(upstream["stream"], true);
        assert_eq!(upstream["model"], "test-model");
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(
            input.len(),
            5,
            "user text, operator note, assistant text, call, output"
        );
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["role"], "developer");
        assert_eq!(input[1]["content"][0]["text"], "operator note");
        assert_eq!(input[2]["content"][0]["text"], "checking");
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[3]["name"], "get_weather");
        assert_eq!(input[3]["arguments"], "{\"city\":\"Seoul\"}");
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(input[4]["output"], "22C");
        assert!(
            !input.iter().any(|item| item["role"] == "system"),
            "codex refuses system items: operator text rides as developer"
        );
        let tools = upstream["tools"].as_array().expect("tools");
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["strict"], false);
        assert_eq!(tools[0]["parameters"]["type"], "object");
    }

    /// Claude Code sends operator text — environment and skill listings,
    /// nested `CLAUDE.md` attachments, task notifications, reminders — as
    /// `role:"system"` messages at the point in the transcript they apply to.
    /// Each one stays at that point as a `developer` item: the role both
    /// gateways take (codex refuses `system` items) with operator authority.
    #[test]
    fn mid_conversation_system_messages_stay_in_place_as_developer_items() {
        for flavor in [Codex, Grok] {
            let body = json!({
                "system": "be terse",
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "system", "content": "environment note"},
                    {"role": "assistant", "content": "hello"},
                    {"role": "user", "content": "next"},
                    {"role": "system", "content": [
                        {"type": "text", "text": "reminder a"},
                        {"type": "text", "text": "reminder b"},
                    ]},
                ],
            });
            let upstream = build(&body, flavor);
            assert_eq!(upstream["instructions"], "be terse", "{flavor:?}");
            let input = upstream["input"].as_array().expect("input");
            assert_eq!(input.len(), 5, "{flavor:?}: one item per message, in order");
            assert_eq!(
                input[1],
                json!({"type": "message", "role": "developer",
                       "content": [{"type": "input_text", "text": "environment note"}]}),
                "{flavor:?}"
            );
            assert_eq!(input[2]["role"], "assistant");
            assert_eq!(input[3]["role"], "user");
            assert_eq!(input[4]["role"], "developer");
            assert_eq!(input[4]["content"][0]["text"], "reminder a\nreminder b");
            assert!(!input.iter().any(|item| item["role"] == "system"));
        }
    }

    /// The prompt cache matches tools → instructions → input as one prefix.
    /// A later turn must only APPEND input items: if a new system message
    /// changed `instructions`, every input token behind it would be a miss
    /// (measured: 26.6% median cache hit on codex, 1.9% on grok, for the turns
    /// where the folded `instructions` grew).
    #[test]
    fn a_later_turn_only_appends_to_the_previous_request() {
        let earlier = json!({
            "system": "be terse",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "system", "content": "environment note"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "now", "input": {}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "12:00"},
                ]},
            ],
        });
        let mut later = earlier.clone();
        let messages = later["messages"].as_array_mut().expect("messages");
        messages.push(json!({"role": "system", "content": "task 7 completed"}));
        messages.push(json!({"role": "assistant", "content": "noted"}));
        messages.push(json!({"role": "user", "content": "go on"}));
        messages.push(json!({"role": "system", "content": "reminder"}));
        for flavor in [Codex, Grok] {
            let before = build(&earlier, flavor);
            let after = build(&later, flavor);
            assert_eq!(before["instructions"], after["instructions"], "{flavor:?}");
            let before = before["input"].as_array().expect("input");
            let after = after["input"].as_array().expect("input");
            assert_eq!(
                &after[..before.len()],
                &before[..],
                "{flavor:?}: prefix kept"
            );
            assert_eq!(after.len(), before.len() + 4, "{flavor:?}");
        }
    }

    /// Edges of the in-place rule: first message, last message, back-to-back
    /// operator messages (two items, never merged), a repeated reminder (kept
    /// every time — its position IS its meaning), an empty one (no item), and
    /// one between a call and its output (order kept: live receipt 2026-11-09,
    /// codex and grok both answered 200).
    #[test]
    fn system_messages_keep_count_and_order_at_every_position() {
        let body = json!({"messages": [
            {"role": "system", "content": "first"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": "now", "input": {}},
            ]},
            {"role": "system", "content": "between call and output"},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "12:00"},
            ]},
            {"role": "system", "content": "reminder"},
            {"role": "system", "content": "reminder"},
            {"role": "system", "content": ""},
            {"role": "system", "content": []},
        ]});
        for flavor in [Codex, Grok] {
            let upstream = build(&body, flavor);
            let shape: Vec<(String, String)> = upstream["input"]
                .as_array()
                .expect("input")
                .iter()
                .map(|item| {
                    let kind = item["role"]
                        .as_str()
                        .or(item["type"].as_str())
                        .unwrap_or("");
                    let text = item["content"][0]["text"]
                        .as_str()
                        .or(item["output"].as_str())
                        .unwrap_or("");
                    (kind.to_string(), text.to_string())
                })
                .collect();
            let expected: Vec<(String, String)> = [
                ("developer", "first"),
                ("user", "hi"),
                ("function_call", ""),
                ("developer", "between call and output"),
                ("function_call_output", "12:00"),
                ("developer", "reminder"),
                ("developer", "reminder"),
            ]
            .iter()
            .map(|(kind, text)| (kind.to_string(), text.to_string()))
            .collect();
            assert_eq!(shape, expected, "{flavor:?}");
            assert_eq!(upstream["instructions"], "", "{flavor:?}");
        }
    }

    /// The billing-header line is Anthropic billing metadata. It is left out
    /// as a whole block, or as the first line of a block — and only there.
    #[test]
    fn the_anthropic_billing_header_never_reaches_a_responses_backend() {
        let header = "x-anthropic-billing-header: cc_version=2.1.284.a20; cc_entrypoint=sdk-ts;";
        let blocks = json!({
            "system": [
                {"type": "text", "text": header},
                {"type": "text", "text": "You are a Claude agent."},
                {"type": "text", "text": format!("{header}\nkeep this line")},
                {"type": "text", "text": format!("quoted: {header}")},
            ],
            "messages": [{"role": "user", "content": "hi"}],
        });
        for flavor in [Codex, Grok] {
            assert_eq!(
                build(&blocks, flavor)["instructions"],
                format!("You are a Claude agent.\nkeep this line\nquoted: {header}"),
                "{flavor:?}"
            );
        }
        let string = json!({
            "system": format!("{header}\nbe terse"),
            "messages": [{"role": "user", "content": "hi"}],
        });
        assert_eq!(build(&string, Codex)["instructions"], "be terse");
        assert_eq!(without_billing_header(header), "");
        assert_eq!(without_billing_header("plain"), "plain");
    }

    /// #239: only THIS backend's own reasoning is replayed. The other
    /// backend's ciphertext, an Anthropic signature and an unsigned summary
    /// are omitted and reported, never sent as a `reasoning` item.
    #[test]
    fn only_this_backends_own_reasoning_is_replayed() {
        let turn = |signature: Value| {
            let mut thinking = json!({"type": "thinking", "thinking": "summary"});
            if !signature.is_null() {
                thinking["signature"] = signature;
            }
            json!({"messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [thinking, {"type": "text", "text": "a"}]},
            ]})
        };
        let own = |flavor: ResponsesFlavor| reasoning_signature(flavor, "enc-123");
        for flavor in [Codex, Grok] {
            let replayed = build(&turn(json!(own(flavor))), flavor);
            assert_eq!(
                replayed["input"][1],
                json!({"type": "reasoning", "summary": [], "encrypted_content": "enc-123"}),
                "{flavor:?}"
            );
            assert_eq!(replayed["input"][2]["role"], "assistant", "{flavor:?}");
            let report = validate_request(&turn(json!(own(flavor))), flavor, false).expect("ok");
            assert!(!report.omitted_fields.contains(&"thinking"), "{flavor:?}");
            let other = if flavor == Codex { Grok } else { Codex };
            for foreign in [
                json!(own(other)),
                json!("EqQBCkgIBhABGAIiQL-anthropic-signature"),
                json!(""),
                Value::Null,
                json!("llmux-rs1:codex:"),
            ] {
                let body = turn(foreign.clone());
                let input = build(&body, flavor)["input"].clone();
                assert!(
                    !input
                        .as_array()
                        .expect("input")
                        .iter()
                        .any(|item| item["type"] == "reasoning"),
                    "{flavor:?} {foreign}: {input}"
                );
                let report = validate_request(&body, flavor, false).expect("ok");
                assert!(
                    report.omitted_fields.contains(&"thinking"),
                    "{flavor:?} {foreign}"
                );
            }
        }
        assert!(is_reasoning_signature(&own(Codex)));
        assert!(!is_reasoning_signature("EqQBCkgIBhABGAIiQL"));
    }

    /// Every turn of a conversation, and every other conversation with the same
    /// tools (a subagent, a new session), goes to the server that has the prefix
    /// in its cache. Without the key a step can reach one that has nothing.
    #[test]
    fn requests_that_can_share_a_cached_prefix_get_one_cache_key() {
        let turns = |texts: &[&str]| -> Vec<Value> {
            let turn = |text| json!({"role": "user", "content": text});
            texts.iter().map(turn).collect()
        };
        let tools = |name: &str| json!([{"name": name, "input_schema": {"type": "object"}}]);
        let ask = |tools: Value, system: &str, texts: &[&str]| json!({"tools": tools, "system": system, "messages": turns(texts)});
        for flavor in [Codex, Grok] {
            let key = |body: &Value| {
                let key = build(body, flavor)["prompt_cache_key"].clone();
                assert!(key.is_string(), "{flavor:?} {body}");
                key
            };
            let first = key(&ask(tools("read"), "main", &["one"]));
            assert_eq!(key(&ask(tools("read"), "main", &["one", "two"])), first);
            assert_eq!(key(&ask(tools("read"), "a subagent", &["three"])), first);
            assert_ne!(key(&ask(tools("write"), "main", &["one"])), first);

            // Spelled differently by the client, identical on the wire: one key.
            let bare = json!({"tools": [{"name": "read"}], "messages": turns(&["x"])});
            let explicit = json!({"tools": [{"name": "read", "input_schema":
                {"type": "object", "properties": {}}, "cache_control": {"type": "ephemeral"}}],
                "messages": turns(&["y"])});
            assert_eq!(key(&bare), key(&explicit));
            let string_system = json!({"system": "be terse", "messages": turns(&["x"])});
            let block_system = json!({"system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=9.9.9;"},
                {"type": "text", "text": "be terse", "cache_control": {"type": "ephemeral"}},
            ], "messages": turns(&["x"])});
            assert_eq!(key(&string_system), key(&block_system));
        }
    }

    /// The Codex CLI and the Grok CLI both ask for it with every request. xAI
    /// also answers with it unasked, which its documents do not promise.
    #[test]
    fn both_providers_are_asked_for_the_encrypted_reasoning() {
        let body = json!({"messages": [{"role": "user", "content": "hi"}]});
        for flavor in [Codex, Grok] {
            let asked = json!(["reasoning.encrypted_content"]);
            assert_eq!(build(&body, flavor)["include"], asked);
        }
    }

    #[test]
    fn structurally_broken_bodies_are_typed_errors() {
        let cases = [
            (json!({"model": "m"}), "messages"),
            (json!({"messages": "hi"}), "messages"),
            (json!({"messages": [42]}), "messages[0]"),
            (
                json!({"messages": [{"role": "user", "content": 7}]}),
                "messages[0].content",
            ),
            (
                json!({"messages": [{"role": "user", "content": [{"text": "no type"}]}]}),
                "messages[0].content[0]",
            ),
            (
                json!({"messages": [{"role": "user", "content": "hi"}], "tools": "all"}),
                "tools",
            ),
            (
                json!({"messages": [{"role": "user", "content": "hi"}],
                       "system": [{"type": "image"}]}),
                "system[0].type",
            ),
        ];
        for (body, expected) in cases {
            let message = reject(&body, Codex);
            assert!(
                message.starts_with(expected),
                "{body} should fail on {expected}: {message:?}"
            );
        }
    }
}
