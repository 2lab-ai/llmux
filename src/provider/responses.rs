//! Shared OpenAI-Responses-API machinery (R5 of `docs/grok/spec.md`): the
//! provider-agnostic token estimate and the Responses-SSE → Anthropic-SSE
//! converter. Per-provider adapters — codex, grok — resolve their own
//! model/effort/headers and hand the request builder a [`RequestPlan`] plus a
//! [`ResponsesFlavor`]; behavior knobs that differ between backends live as
//! plan flags or the flavor, never as forks of the translation itself.
//!
//! Request TRANSLATION and validation live in [`super::responses_request`] and
//! are re-exported here, so `provider::responses` remains the single façade.

use serde_json::{json, Value};

use super::messages_out::{self, unavailable_safeguard_results, BlockKind};
use crate::proxy::sse::{
    event_data, event_json, responses_usage, ResponseBoundary, SseTransform, StreamUsage,
    Unconfirmed,
};

mod items;
mod phases;
mod search;
use items::{OutputItems, TextData, ToolData};
pub(crate) use phases::{LatePhases, PhaseSession};
use search::Search;
pub(crate) use search::SEARCH_ID_PREFIX;

/// Request-side surface, re-exported so `provider::responses` stays the single
/// façade every caller (proxy, adapters) imports from. The implementation —
/// and every request-shape check — lives in [`super::responses_request`]; this
/// module owns only [`RequestPlan`] (the adapter-filled knob bag), the token
/// estimate, and the response-side converter.
///
/// `build_responses_body` takes the flavor as a THIRD ARGUMENT rather than as a
/// `RequestPlan` field, so the plan stays a pure per-request knob bag and the
/// flavor cannot be silently defaulted by a caller that forgets to set it.
pub use super::responses_request::{
    build_responses_body, validate_request, CompatibilityReport, ResponsesFlavor,
};

/// Request path appended to a Responses-API upstream base URL.
pub const RESPONSES_PATH: &str = "/responses";

/// RFC-4122-shaped v4 UUID from the OS CSPRNG (no uuid crate dependency).
pub(crate) fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if let Err(err) = getrandom::fill(&mut bytes) {
        // Same policy as the OAuth PKCE generator: never degrade entropy.
        panic!("OS CSPRNG unavailable: {err}");
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// The human-readable message of an `error` value in EITHER wire shape:
/// the OpenAI object (`{"message": …}`) or the xAI plain string.
fn error_message_any_shape(error: &Value) -> Option<String> {
    if let Some(s) = error.as_str() {
        return Some(s.to_string());
    }
    error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Why the provider gave up on a turn.
#[derive(Debug)]
struct Failure {
    message: String,
    /// The request itself is at fault, so sending it again cannot help.
    rejected: bool,
}

impl Failure {
    /// Read a failed response or an `error` event, which can also be flat.
    fn read(holder: &Value) -> Option<Self> {
        let error = holder
            .get("error")
            .filter(|e| !e.is_null())
            .unwrap_or(holder);
        let code = error["code"].as_str().unwrap_or_default();
        let message = error_message_any_shape(error).or_else(|| match code {
            "" => None,
            // Claude Code compacts on these words.
            "context_length_exceeded" => {
                Some("The input exceeds the context window of this model.".into())
            }
            code => Some(code.into()),
        })?;
        // The codex client ends the turn on these instead of resending it
        // (openai/codex `parse_terminal_provider_error` @ 2200e59). Its quota
        // and access codes are left out: another account can still pass.
        let rejected = matches!(
            code,
            "context_length_exceeded"
                | "invalid_prompt"
                | "content_policy_violation"
                | "misalignment_policy_violation"
                | "cyber_policy"
                | "bio_policy"
                | "audio_too_large"
                | "audio_too_short"
                | "invalid_audio"
                | "invalid_audio_data"
                | "invalid_audio_format"
                | "missing_audio_sample_rate"
        );
        Some(Self { message, rejected })
    }
}

/// Adapter-resolved knobs for one upstream Responses body. The adapter owns
/// model + effort RESOLUTION (per-request pass-through, clamping); this module
/// owns the translation.
pub struct RequestPlan<'a> {
    /// Model slug requested upstream (already resolved by the adapter).
    pub upstream_model: &'a str,
    /// Resolved + clamped `reasoning.effort`; `None` omits the `reasoning`
    /// field entirely (the only universally-accepted wire form).
    pub effort: Option<String>,
    /// `service_tier: "priority"` (codex fast mode). Grok has no tier.
    pub priority_tier: bool,
}

/// Total UTF-8 characters of every string anywhere under `value` (recurses
/// arrays and object values). The atom of the chars/4 token estimate.
fn section_chars(value: &Value) -> u64 {
    match value {
        Value::String(s) => s.chars().count() as u64,
        Value::Array(items) => items.iter().map(section_chars).sum(),
        Value::Object(map) => map.values().map(section_chars).sum(),
        _ => 0,
    }
}

/// [`section_chars`] for a Messages `messages` array, minus the `signature`
/// of every `thinking` / `redacted_thinking` CONTENT BLOCK: opaque ciphertext
/// the model never reads as text. An llmux reasoning signature is ~8K
/// characters for a few dozen reasoning tokens (spec §R4), so counting it
/// would inflate the estimate by thousands of tokens per assistant turn.
///
/// Only a block in a message's `content` array qualifies — never a value
/// inside a tool's arbitrary `input`, however it is shaped.
fn messages_chars(messages: &Value) -> u64 {
    let Some(messages) = messages.as_array() else {
        return section_chars(messages);
    };
    messages
        .iter()
        .map(|message| match message {
            Value::Object(map) => map
                .iter()
                .map(|(key, value)| match (key.as_str(), value) {
                    ("content", Value::Array(blocks)) => blocks.iter().map(block_chars).sum(),
                    _ => section_chars(value),
                })
                .sum(),
            other => section_chars(other),
        })
        .sum()
}

/// Count schema-like arguments as JSON, not just their string values. Only
/// top-level reasoning blocks can carry opaque, non-prompt data.
fn block_chars(block: &Value) -> u64 {
    let Some(fields) = block.as_object() else {
        return section_chars(block);
    };
    let kind = block.get("type").and_then(Value::as_str);
    fields
        .iter()
        .map(|(key, value)| match (kind, key.as_str()) {
            (Some("thinking" | "redacted_thinking"), "signature")
            | (Some("redacted_thinking"), "data") => 0,
            (Some("tool_use"), "input") => serialized_chars(value),
            _ => section_chars(value),
        })
        .sum()
}

/// Characters of the COMPACT serialized JSON of `value` — object keys,
/// delimiters and non-string scalars included, unlike [`section_chars`].
/// Key order does not change the count, so the result is stable whether or
/// not serde_json preserves insertion order.
fn serialized_chars(value: &Value) -> u64 {
    value.to_string().chars().count() as u64
}

/// Estimate a JSON schema or tool declaration, including its keys and scalars.
pub(crate) fn estimate_json_tokens(value: &Value) -> u64 {
    serialized_chars(value) / 4
}

/// Estimate a prose section such as `system`, without a minimum charge.
pub fn estimate_section_tokens(value: &Value) -> u64 {
    section_chars(value) / 4
}

/// [`estimate_section_tokens`] for the `messages` section: thinking-block
/// signatures are not counted ([`messages_chars`]).
pub fn estimate_messages_tokens(messages: &Value) -> u64 {
    messages_chars(messages) / 4
}

/// Legacy Messages estimate for Gemini, OpenRouter and source diagnostics.
/// Codex and Grok preflight count translated text instead. Never use this
/// heuristic in place of a measured response or for billing.
pub fn estimate_input_tokens(body: &Value) -> u64 {
    let mut total = 0u64;
    if let Some(system) = body.get("system") {
        total += section_chars(system);
    }
    if let Some(messages) = body.get("messages") {
        total += messages_chars(messages);
    }
    if let Some(tools) = body.get("tools") {
        total += serialized_chars(tools);
    }
    (total / 4).max(1)
}

// ---------------------------------------------------------------------------
// Response conversion: Responses SSE → Anthropic SSE
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockState {
    Open,
    /// A statusless output_item.done needs a successful turn or an explicit
    /// item completion. A cap alone cannot confirm it.
    /// Do not release the block stop (which can trigger execution) just yet.
    Provisional,
    /// The item has closed. Only a final argument snapshot may fill its input.
    AwaitingInput,
    Done,
    Interrupted,
}

/// The single byte appended to an interrupted tool call's arguments so the
/// client's accumulated `partial_json` cannot parse into anything runnable.
/// See the §3b contract in `docs/responses-compatibility/trace.md`.
const TRUNCATION_MARKER: &str = "{";

/// Whether accumulated function-call arguments form a runnable Anthropic
/// `tool_use.input`: an empty buffer (a genuinely argument-less call) or a
/// complete JSON OBJECT. Scalars and arrays are valid JSON but are NOT valid
/// `input`, so they are refused exactly as hard as truncated bytes.
fn tool_args_executable(args: &str) -> bool {
    args.is_empty()
        || serde_json::from_str::<Value>(args)
            .map(|v| v.is_object())
            .unwrap_or(false)
}

/// The standalone phase-replay adapter can defer a start until its label is
/// known. Client delivery must stream even when no session can be scoped.
#[derive(Debug)]
enum PhaseDelivery {
    Buffered,
    Client(Option<PhaseSession>),
    /// Internal return adapter: parked text blocks can close by index.
    IndexedReturn,
}

/// One emitted fragment of an upstream text part. The same part can resume
/// at a different wire index after another item claims the stream.
#[derive(Debug)]
struct PhaseSegment {
    id: ulid::Ulid,
    wire_index: usize,
    bytes: std::ops::Range<usize>,
}

/// One upstream CONTENT PART's accumulated content. Blocks are keyed by
/// upstream identity, not by arrival order: a part keeps its own buffer while
/// a different one holds the single Anthropic wire slot, so interleaved
/// streams never lose or merge content.
///
/// Each item can carry several interleaved content or summary parts.
/// `output_item.done` closes the item, not just its first part.
#[derive(Debug)]
struct AggBlock {
    /// First upstream event for this part; resolving an alias is not a new arrival.
    received: u64,
    kind: BlockKind,
    item: usize,
    /// `None` identifies the signed reasoning block, separate from summaries,
    /// and a web search.
    part: Option<u64>,
    /// A web search of the provider. It has the kind and the place of a signed
    /// reasoning block, and goes out in one piece.
    search: Option<Search>,
    phase: Option<String>,
    /// Each wire start can cover only a slice of this upstream part. Record
    /// byte ranges, not copies of the text; publish only on a valid terminal.
    phase_segments: Vec<PhaseSegment>,
    /// A full snapshot may repeat, but no later event may revise it.
    snapshot: bool,
    text: String,
    tool_id: String,
    tool_name: String,
    tool_args: String,
    /// The original announcement is a prefix of the accumulated payload.
    announced_bytes: Option<usize>,
    /// Index from start until stop. Only the internal Responses adapter can
    /// have indexed text blocks outside the single Messages `open_pos`.
    wire_index: Option<usize>,
    /// Whether this block has EVER held the wire. Set in `start_wire` and
    /// never reset — `wire_index` is cleared on close, so it cannot tell "not
    /// yet opened" from "already finished", and a block that never opens must
    /// stay pending even when it has no bytes to pump.
    wired: bool,
    /// Bytes of the payload already emitted as deltas. Deltas are appended as
    /// whole strings, so this is always on a char boundary.
    emitted: usize,
    state: BlockState,
    /// `thinking.signature` for a block carrying the backend's own reasoning
    /// ([`super::responses_request::reasoning_signature`]); empty otherwise.
    signature: String,
    /// The streamed `signature_delta` for [`Self::signature`] went out.
    signature_sent: bool,
}

impl AggBlock {
    /// The place of an announced item that has not finished. The signature of
    /// reasoning can still change, and a sent one cannot be taken back. A web
    /// search has no result yet.
    fn reserved(&self) -> bool {
        self.kind == BlockKind::Thinking && self.part.is_none() && self.state == BlockState::Open
    }

    /// The payload this block streams: arguments for a tool, text otherwise.
    fn payload(&self) -> &str {
        match self.kind {
            BlockKind::ToolUse => &self.tool_args,
            _ => &self.text,
        }
    }

    fn check_tool_name(&self, item: &Value) -> Result<(), &'static str> {
        if item.get("name").is_some_and(|n| n != &self.tool_name) {
            return Err("conflicting tool identity");
        }
        Ok(())
    }

    fn text_block(&self, text: &str) -> Value {
        let mut block = json!({"type": "text", "text": text});
        if let Some(phase) = &self.phase {
            block[super::responses_request::PHASE_FIELD] = json!(phase);
        }
        block
    }

    /// Repeated announcements must match the original prefix, not the
    /// growing payload. An announcement can also arrive after the first delta.
    fn announce(&mut self, data: &Value) -> Result<(), &'static str> {
        let prefix = data.as_str().ok_or("expected a string output payload")?;
        if Self::seeds_prefix(self.payload(), self.announced_bytes, prefix)? {
            self.append(data, false)?;
        }
        self.announced_bytes = Some(prefix.len());
        Ok(())
    }

    fn seeds_prefix(
        current: &str,
        announced: Option<usize>,
        prefix: &str,
    ) -> Result<bool, &'static str> {
        if current.is_empty() && announced.is_none() {
            return Ok(true);
        }
        if !current.starts_with(prefix) || announced.is_some_and(|len| prefix.len() != len) {
            return Err("conflicting output announcement");
        }
        Ok(false)
    }

    /// Deltas append; a snapshot includes the bytes already delivered. Never
    /// overwrite those bytes, or split a finished call into a second block.
    fn append(&mut self, data: &Value, full: bool) -> Result<(), &'static str> {
        let mut bytes = data.as_str().ok_or("expected a string output payload")?;
        let payload = match self.kind {
            BlockKind::ToolUse => &mut self.tool_args,
            _ => &mut self.text,
        };
        if full {
            bytes = bytes
                .strip_prefix(payload.as_str())
                .ok_or("conflicting output snapshot")?;
        }
        // An item close ends delta routing, but may still owe a full snapshot.
        let owes_snapshot = self.kind == BlockKind::Text || self.state == BlockState::AwaitingInput;
        if !bytes.is_empty()
            && (self.snapshot || (self.state != BlockState::Open && !(full && owes_snapshot)))
        {
            return Err("output changed after completion");
        }
        self.snapshot |= full;
        payload.push_str(bytes);
        Ok(())
    }

    fn has_complete_input(&self) -> bool {
        // An empty announcement isn't a completed no-argument call.
        (self.snapshot || !self.tool_args.is_empty()) && tool_args_executable(&self.tool_args)
    }

    fn apply_tool_item(&mut self, item: &Value, added: bool) -> Result<(), &'static str> {
        if self.state == BlockState::Done && item.get("status").is_some_and(|s| s != "completed") {
            return Err("conflicting final tool status");
        }
        if added {
            if let Some(args) = item.get("arguments") {
                self.announce(args)?;
            }
            return Ok(());
        }
        if let Some(args) = item.get("arguments") {
            self.append(args, true)?;
        }
        let runnable = self.has_complete_input();
        self.state = match item.get("status") {
            Some(s) if s == "incomplete" => BlockState::Interrupted,
            Some(s) if s != "completed" => return Err("invalid final tool status"),
            _ if self.state == BlockState::Interrupted => {
                return Err("conflicting final tool status")
            }
            Some(_) if runnable => BlockState::Done,
            _ if !runnable => BlockState::AwaitingInput,
            None if self.state != BlockState::Done => BlockState::Provisional,
            _ => self.state,
        };
        Ok(())
    }

    /// Payload not yet sent to the client as a delta.
    fn unemitted(&self) -> &str {
        let payload = self.payload();
        &payload[self.emitted.min(payload.len())..]
    }
}

/// Whether an Anthropic Messages request asks for server-side tool-use
/// review: a top-level `safeguards` array carrying a `dangerous_tool_use`
/// entry (Claude Code auto mode). Anything else — absent, not an array, no
/// such entry — is `false`.
pub fn requests_tool_use_review(body: &Value) -> bool {
    body.get("safeguards")
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|e| e.get("type").and_then(Value::as_str) == Some("dangerous_tool_use"))
        })
}

/// Whether the client asked for thinking (`thinking.type` `enabled` or
/// `adaptive`). Only such a client gets the backend's reasoning back as a
/// `thinking` block (spec §R4) — the Anthropic API never sends a thinking
/// block to a client that did not ask, and a simple client reading
/// `content[0].text` must not find one there.
pub fn requests_thinking(body: &Value) -> bool {
    matches!(
        body.pointer("/thinking/type").and_then(Value::as_str),
        Some("enabled" | "adaptive")
    )
}

/// The cache routing key for a translated Responses request: a UUID-shaped
/// SHA-256 over the start of the prompt it can share with other requests — the
/// UPSTREAM `tools`, or `instructions` when it sends no tools. Hashing what goes
/// on the wire (not the client JSON) gives every request whose cached prefix is
/// identical the same key, however the client spelled it (a string or a block
/// `system`, a tool with or without a default schema, a billing-header line).
///
/// Both backends cache the rendered prefix tools → instructions → input on the
/// server that read it, and the key picks the server: `prompt_cache_key`, on
/// Codex also as `session-id`. Keying by the prefix gives every request that
/// CAN reuse a cached prefix the same route — each turn of a conversation, a
/// session's subagents, a new conversation with the same tool set — and spreads
/// different tool sets across routes. The key changes only when that prefix
/// itself changes (new tools mid-conversation), when there is no cached prefix
/// to keep anyway.
/// Sharing needs byte-identical tools: a per-session tool description gives
/// each session its own route (one cold start per session).
///
/// Measured on the live codex gateway, 2026-11-10 (spec §R4): a new
/// conversation under its OWN key read 0 of a 17K-token shared prefix from
/// cache (3/3); under the shared key it read 16,896 (3/3). Same tools with
/// different instructions: 16,640 of 16,845 cached under a shared key, 0
/// under its own — the tools part is shared before the instructions differ.
/// A per-conversation key (#275) therefore threw that prefix away.
pub fn prefix_cache_key(upstream: &Value) -> String {
    use sha2::{Digest as _, Sha256};
    let tools = upstream
        .get("tools")
        .filter(|tools| tools.as_array().is_some_and(|tools| !tools.is_empty()));
    let mut hasher = Sha256::new();
    hasher.update(b"llmux-prefix-key-v1\0");
    match tools {
        Some(tools) => {
            hasher.update(b"tools\0");
            hasher.update(tools.to_string().as_bytes());
        }
        None => {
            hasher.update(b"instructions\0");
            let instructions = upstream.get("instructions").unwrap_or(&Value::Null);
            hasher.update(instructions.to_string().as_bytes());
        }
    }
    digest_uuid(hasher.finalize().into())
}

/// Stable UUID-shaped identifiers; callers domain-separate their own inputs.
pub(crate) fn digest_uuid(digest: [u8; 32]) -> String {
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 9562 version 8 (custom) + variant bits: a well-formed UUID, the
    // shape the codex CLI sends in both places.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Stateful Responses→Anthropic SSE converter. One instance per upstream
/// response; feed COMPLETE upstream events in, get well-formed Anthropic SSE
/// bytes out (`event: <type>\ndata: <json>\n\n`, indexes sequenced).
#[derive(Debug)]
pub struct ResponsesSseConverter {
    /// Fallback response stamp. A client override is display-only; it must
    /// never reach the served model used for accounting.
    model: String,
    client_model: Option<String>,
    /// Short provider tag stamped into synthesized message ids
    /// (`msg_{tag}_…`) and diagnostic logs. `"codex"` is the historical
    /// default (codex was the first Responses backend); grok passes its own
    /// via [`Self::with_tag`].
    tag: &'static str,
    started: bool,
    finished: bool,
    message_id: String,
    next_index: usize,
    /// Position in `blocks` of the item currently holding the single open
    /// Anthropic content block. Anthropic SSE allows exactly one open block at
    /// a time, so every other item's content stays buffered in its `AggBlock`
    /// until this slot frees up — it is NEVER appended to whichever block
    /// happens to be last.
    open_pos: Option<usize>,
    saw_tool_use: bool,
    pub(crate) endpoint: crate::tui::Endpoint,
    usage: StreamUsage,
    blocks: Vec<AggBlock>,
    stop_reason: Option<String>,
    error: Option<Failure>,
    /// Verbatim upstream `usage` object from the terminal event, kept for the
    /// codex trace (input_tokens / input_tokens_details.cached_tokens /
    /// output_tokens / output_tokens_details.reasoning_tokens / total_tokens) —
    /// the reduced `StreamUsage` drops the reasoning + total splits we want to
    /// diagnose token issues from the log.
    raw_usage: Option<Value>,
    /// Count of upstream SSE events parsed (any `data:` event), so the trace
    /// can show whether the stream produced events at all vs. hung.
    events_seen: u64,
    /// The client asked for tool-use review; see
    /// [`Self::with_safeguards_requested`].
    safeguards_requested: bool,
    /// Tool ids announced in a streamed `content_block_start`, in order — the
    /// exact set the streamed `safeguard_results` must cover.
    announced_tool_ids: Vec<String>,
    /// Hand the backend's reasoning back as signed `thinking` blocks; see
    /// [`Self::with_reasoning_replay`].
    reasoning_flavor: Option<ResponsesFlavor>,
    phase_flavor: Option<ResponsesFlavor>,
    phase_delivery: PhaseDelivery,
    confirmed_tools_only: bool,
    saw_refusal: bool,
    items: OutputItems,
    boundary: ResponseBoundary,
}

impl ResponsesSseConverter {
    /// [`Self::with_model`] the default Codex model.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_model(super::codex::CODEX_MODEL.to_string())
    }

    /// Converter that stamps `model` into the synthesized Anthropic response.
    pub fn with_model(model: String) -> Self {
        Self {
            model,
            client_model: None,
            tag: "codex",
            started: false,
            finished: false,
            message_id: String::new(),
            next_index: 0,
            open_pos: None,
            saw_tool_use: false,
            endpoint: crate::tui::Endpoint::Anthropic,
            usage: StreamUsage::default(),
            blocks: Vec::new(),
            stop_reason: None,
            error: None,
            raw_usage: None,
            events_seen: 0,
            safeguards_requested: false,
            announced_tool_ids: Vec::new(),
            reasoning_flavor: None,
            phase_flavor: None,
            phase_delivery: PhaseDelivery::Buffered,
            confirmed_tools_only: false,
            saw_refusal: false,
            items: OutputItems::default(),
            boundary: ResponseBoundary::default(),
        }
    }

    /// Set the optional client-facing model-name override (see
    /// [`Self::client_model`]). Builder-style so the provider can chain it
    /// after [`Self::with_model`].
    pub fn with_client_model(mut self, client_model: Option<String>) -> Self {
        self.client_model = client_model;
        self
    }

    /// Set the provider tag (message-id prefix + log field). Builder-style,
    /// like [`Self::with_client_model`].
    pub fn with_tag(mut self, tag: &'static str) -> Self {
        self.tag = tag;
        self
    }

    /// Answer the client's `dangerous_tool_use` safeguard (see
    /// [`requests_tool_use_review`]) with `safeguard_results` on the terminal
    /// `message_delta` and the aggregate. Off by default, which keeps the
    /// response byte-shape unchanged for clients that did not ask.
    pub fn with_safeguards_requested(mut self, requested: bool) -> Self {
        self.safeguards_requested = requested;
        self
    }

    /// Return each upstream `reasoning` item that carries `encrypted_content`
    /// as a `thinking` block (empty text, the ciphertext in its `signature`,
    /// spec §R4) at the item's position, so the client sends it back and the
    /// next request replays it. `None` (default) keeps the response shape
    /// unchanged: set only for a client that asked for thinking
    /// ([`requests_thinking`]).
    pub fn with_reasoning_replay(mut self, flavor: Option<ResponsesFlavor>) -> Self {
        self.reasoning_flavor = flavor;
        self
    }

    /// Opt in only for clients that carry text block metadata across turns.
    pub fn with_phase_replay(mut self, flavor: Option<ResponsesFlavor>) -> Self {
        self.phase_flavor = flavor;
        self
    }

    /// The internal Messages → Responses adapter can match overlapping text
    /// by block index. Delay only the stop when the phase isn't known yet.
    pub(crate) fn with_indexed_return(mut self) -> Self {
        self.phase_delivery = PhaseDelivery::IndexedReturn;
        self
    }

    /// Claude Code may try even a malformed tool block and send a tool error
    /// back. Hold the start itself, not just argument bytes or the stop.
    pub(crate) fn with_client_delivery(
        mut self,
        confirmed_tools_only: bool,
        phase_session: Option<PhaseSession>,
    ) -> Self {
        self.confirmed_tools_only = confirmed_tools_only;
        self.phase_delivery = PhaseDelivery::Client(phase_session);
        self
    }

    /// Queue the signed `thinking` block for reasoning `item` (spec §R4) when
    /// replay is on and the item carries `encrypted_content`. Codex announces an
    /// item with a ciphertext that does not hold the reasoning yet (53 of 53
    /// items, 2026-12-28), so the announcement only takes the block's place and
    /// the finished item's ciphertext replaces the announced one.
    fn queue_reasoning(&mut self, out: &mut Vec<u8>, id: usize, item: &Value) {
        let Some(flavor) = self.reasoning_flavor else {
            return;
        };
        let Some(encrypted) = item["encrypted_content"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        self.ensure_started(out);
        let pos = self
            .position_of(id, None)
            .unwrap_or_else(|| self.push_block(id, None, BlockKind::Thinking));
        if self.blocks[pos].state == BlockState::Open {
            self.blocks[pos].signature =
                super::responses_request::reasoning_signature(flavor, encrypted);
        }
    }

    fn client_facing_model(&self) -> &str {
        self.client_model.as_deref().unwrap_or(&self.model)
    }

    fn ensure_started(&mut self, out: &mut Vec<u8>) {
        if self.started {
            return;
        }
        self.started = true;
        if self.message_id.is_empty() {
            self.message_id = messages_out::message_id(self.tag);
        }
        messages_out::message_start(
            out,
            &self.message_id,
            self.client_facing_model(),
            StreamUsage::default().message_usage(self.endpoint),
        );
    }

    /// Index of the content PART within its item: `content_index` for message
    /// content, `summary_index` for reasoning summaries (the analogue). Events
    /// that address the item as a whole — `output_item.added/done` — carry
    /// neither and address part 0, the part every item starts with.
    fn part_index(value: &Value) -> u64 {
        value
            .get("content_index")
            .or_else(|| value.get("summary_index"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    fn position_of(&self, item: usize, part: Option<u64>) -> Option<usize> {
        self.blocks
            .iter()
            .position(|b| b.item == item && b.part == part)
    }

    fn push_block(&mut self, item: usize, part: Option<u64>, kind: BlockKind) -> usize {
        let phase = self
            .blocks
            .iter()
            .find(|b| b.item == item)
            .and_then(|b| b.phase.clone());
        // Summary text goes in front of the reserved signature, which would
        // otherwise hold it back until the item ends.
        let at = self
            .position_of(item, None)
            .filter(|&pos| self.blocks[pos].reserved())
            .unwrap_or(self.blocks.len());
        let block = AggBlock {
            received: self.events_seen,
            kind,
            part,
            search: None,
            item,
            phase,
            phase_segments: Vec::new(),
            snapshot: false,
            text: String::new(),
            tool_id: String::new(),
            tool_name: String::new(),
            tool_args: String::new(),
            announced_bytes: None,
            wire_index: None,
            wired: false,
            emitted: 0,
            state: BlockState::Open,
            signature: String::new(),
            signature_sent: false,
        };
        self.blocks.insert(at, block);
        at
    }

    fn route(&mut self, item: usize, part: u64, kind: BlockKind, received: u64) -> usize {
        let pos = self
            .position_of(item, Some(part))
            .unwrap_or_else(|| self.push_block(item, Some(part), kind));
        self.blocks[pos].received = self.blocks[pos].received.min(received);
        pos
    }

    fn tool_item(&mut self, pos: usize, item: &Value, added: bool) -> Result<(), &'static str> {
        let initial = self.blocks[pos].tool_id.is_empty();
        if initial {
            let (Some(call), Some(name)) = (item["call_id"].as_str(), item["name"].as_str()) else {
                return Err("missing tool identity");
            };
            if call.trim().is_empty()
                || name.trim().is_empty()
                || self.blocks.iter().any(|b| b.tool_id == call)
            {
                return Err("invalid tool identity");
            }
            self.blocks[pos].tool_id = call.to_owned();
            self.blocks[pos].tool_name = name.to_owned();
            self.saw_tool_use = true;
        }
        let block = &mut self.blocks[pos];
        block.check_tool_name(item)?;
        if initial && added && item.get("arguments").is_none() {
            block.announced_bytes = Some(0);
        }
        // A repeated announcement can contradict a close still in the queue.
        self.items.tool_data(block, ToolData::Item { added }, item)
    }

    /// Announcements, item snapshots and the terminal output array share the
    /// same buffers. Only a new announcement takes the wire immediately.
    fn output_item(
        &mut self,
        out: &mut Vec<u8>,
        item: &Value,
        id: usize,
        added: bool,
    ) -> Result<(), &'static str> {
        let existing = self.position_of(id, Some(0));
        if !item.is_object() || (added && item.get("type").is_none()) {
            return Err("missing or conflicting output item type");
        }
        let Some(kind) = self.items.kind(id) else {
            if item["type"] == "web_search_call" {
                self.search_item(out, item, id, added);
            }
            return if item["type"].is_string() {
                Ok(()) // Unsupported but still owns its addresses.
            } else {
                Err("unknown output item")
            };
        };
        if kind == BlockKind::Thinking {
            self.queue_reasoning(out, id, item);
        } else {
            self.ensure_started(out);
            let pos = existing.unwrap_or_else(|| self.push_block(id, Some(0), kind));
            if kind == BlockKind::ToolUse {
                self.tool_item(pos, item, added)?;
            } else {
                self.message_item(item, id, added, self.events_seen)?;
            }
            if added && existing.is_none() {
                self.claim_wire(out, pos);
                self.pump(out, pos);
            }
        }
        if !added {
            if kind != BlockKind::ToolUse {
                for block in self.blocks.iter_mut().filter(|b| b.item == id) {
                    block.state = BlockState::Done;
                }
            }
            self.flush_pending(out);
        }
        Ok(())
    }

    /// The announcement of a web search only takes its place, the finished item
    /// has the result. The last event cannot add to it: OpenAI's lists no items,
    /// and xAI's gives every search the pages of all of them (2026-12-29).
    fn search_item(&mut self, out: &mut Vec<u8>, item: &Value, id: usize, added: bool) {
        let pos = self
            .position_of(id, None)
            .unwrap_or_else(|| self.push_block(id, None, BlockKind::Thinking));
        let block = &mut self.blocks[pos];
        let search = block.search.get_or_insert_default();
        if !added && block.state == BlockState::Open {
            *search = Search::read(id, item);
            block.state = BlockState::Done;
            self.ensure_started(out);
            self.flush_pending(out);
        }
    }

    fn message_item(
        &mut self,
        item: &Value,
        id: usize,
        added: bool,
        received: u64,
    ) -> Result<(), &'static str> {
        if let (Some(flavor), Some(phase)) = (self.phase_flavor, item["phase"].as_str()) {
            if super::responses_request::known_phase(phase) {
                let phase = format!("{}:{phase}", flavor.label());
                for block in self.blocks.iter_mut().filter(|b| b.item == id) {
                    if block
                        .phase
                        .as_ref()
                        .is_some_and(|previous| previous != &phase)
                    {
                        return Err("conflicting message phase");
                    }
                    block.phase = Some(phase.clone());
                }
            }
        }
        let Some(content) = item.get("content") else {
            return Ok(());
        };
        let parts = content.as_array().ok_or("invalid message content")?;
        for (i, part) in parts.iter().enumerate() {
            if part["type"] == "output_text" {
                let pos = self.route(id, i as u64, BlockKind::Text, received);
                if added {
                    self.items.announce_text(
                        &mut self.blocks[pos],
                        received,
                        i as u64,
                        &part["text"],
                    )?;
                } else {
                    self.blocks[pos].append(&part["text"], true)?;
                }
            }
        }
        Ok(())
    }

    fn terminal_output(
        &mut self,
        out: &mut Vec<u8>,
        response: Option<&Value>,
    ) -> Result<(), &'static str> {
        if let Some(r) = response {
            if r.get("status").is_some_and(|s| s != "completed") || !r["error"].is_null() {
                return Err("upstream response did not complete");
            }
        }
        self.reconcile_output(out, response, false)?;
        if self
            .blocks
            .iter()
            .any(|b| b.kind == BlockKind::ToolUse && b.tool_args.is_empty() && !b.snapshot)
        {
            return Err("missing final tool arguments");
        }
        Ok(())
    }

    fn reconcile_output(
        &mut self,
        out: &mut Vec<u8>,
        response: Option<&Value>,
        capped: bool,
    ) -> Result<(), &'static str> {
        let output = match response.and_then(|r| r.get("output")) {
            Some(items) => items
                .as_array()
                .ok_or("invalid response output")?
                .as_slice(),
            None => &[],
        };
        let keys = self.items.terminal(output, &self.blocks, capped)?;
        self.replay_text(None)?;
        self.items.resolve_pending(&mut self.blocks)?;
        for (item, key) in output.iter().zip(keys) {
            let capped_call = capped && self.items.kind(key) == Some(BlockKind::ToolUse);
            if capped_call && item["status"] != "completed" {
                // Only a repeat of an already confirmed call can omit status.
                // Pass those repeats to the ordinary status and snapshot checks.
                let Some(pos) = self.position_of(key, Some(0)) else {
                    continue;
                };
                let block = &mut self.blocks[pos];
                if block.state != BlockState::Done {
                    block.check_tool_name(item)?;
                    block.state = BlockState::Interrupted;
                    continue;
                }
            }
            self.output_item(out, item, key, false)?;
            // A completed item in a capped batch still owes a valid object.
            // Treating it as interrupted would release earlier recovered calls
            // even though the batch violated the completion contract.
            if capped_call
                && !self.blocks.iter().any(|b| {
                    b.item == key && b.kind == BlockKind::ToolUse && b.state == BlockState::Done
                })
            {
                return Err("invalid completed tool in capped response");
            }
        }
        Ok(())
    }

    fn replay_text(&mut self, linked: Option<usize>) -> Result<(), &'static str> {
        let writes = self.items.take_text(linked)?;
        if writes.is_empty() {
            return Ok(());
        }
        for (id, write) in writes {
            let pos = self.route(id, write.part, BlockKind::Text, write.received);
            match write.data {
                TextData::Announcement(prefix) => self.blocks[pos].announce(&prefix)?,
                TextData::Delta(bytes) => self.blocks[pos].append(&Value::String(bytes), false)?,
                TextData::Snapshot(data) => self.blocks[pos].append(&data, true)?,
                TextData::PartDone(data) => {
                    self.blocks[pos].append(&data, true)?;
                    self.blocks[pos].state = BlockState::Done;
                }
                TextData::ItemDone(item) => {
                    self.message_item(&item, id, false, write.received)?;
                    for block in self.blocks.iter_mut().filter(|b| b.item == id) {
                        block.state = BlockState::Done;
                    }
                }
            }
        }
        // A late announcement can have an existing block, but the first
        // deferred byte determines its position. Starts form a fixed prefix:
        // only reorder the unpublished suffix, once per batch, before flush.
        let first = self.blocks.partition_point(|b| b.wired);
        self.blocks[first..].sort_by_key(|b| b.received);
        Ok(())
    }

    fn output_event(
        &mut self,
        out: &mut Vec<u8>,
        ty: &str,
        value: &Value,
    ) -> Result<(), &'static str> {
        let kind = match ty {
            "response.output_item.added" | "response.output_item.done" => None,
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                Some(BlockKind::ToolUse)
            }
            "response.output_text.delta" | "response.output_text.done" => Some(BlockKind::Text),
            "response.content_part.done" if value["part"]["type"] == "output_text" => {
                Some(BlockKind::Text)
            }
            "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done" => Some(BlockKind::Thinking),
            _ => return Ok(()),
        };
        let part = Self::part_index(value);
        if kind == Some(BlockKind::ToolUse) && part != 0 {
            return Err("invalid tool argument part");
        }
        let Some(id) = self
            .items
            .event(&self.blocks, self.events_seen, ty, value, kind)?
        else {
            return Ok(()); // Deferred arguments or a repeated anonymous close.
        };
        self.items.resolve_pending(&mut self.blocks)?;
        if self.items.kind(id) == Some(BlockKind::Text) {
            self.replay_text(Some(id))?;
        }
        let Some(kind) = kind else {
            return self.output_item(out, &value["item"], id, ty.ends_with(".added"));
        };
        let pos = if kind == BlockKind::ToolUse {
            let pos = self
                .position_of(id, Some(part))
                .ok_or("arguments for unknown tool")?;
            self.blocks[pos].check_tool_name(value)?;
            pos
        } else {
            self.ensure_started(out);
            self.route(id, part, kind, self.events_seen)
        };
        let full = ty.ends_with(".done");
        let payload = if !full {
            &value["delta"]
        } else if kind == BlockKind::ToolUse {
            &value["arguments"]
        } else if ty.ends_with("_part.done") {
            &value["part"]["text"]
        } else {
            &value["text"]
        };
        if kind == BlockKind::ToolUse {
            let action = if full {
                ToolData::Snapshot
            } else {
                ToolData::Delta
            };
            self.items
                .tool_data(&mut self.blocks[pos], action, payload)?;
        } else {
            self.blocks[pos].append(payload, full)?;
        }
        if ty.ends_with("_part.done") {
            self.blocks[pos].state = BlockState::Done;
            self.flush_pending(out);
        } else if self.blocks[pos].state != BlockState::Done {
            self.wire_and_pump(out, pos);
        }
        Ok(())
    }

    /// Only the internal Responses adapter accepts overlapping text. It can
    /// route every delta and late stop by index without occupying the slot.
    fn start_wire(&mut self, out: &mut Vec<u8>, pos: usize) {
        if self.blocks[pos].wire_index.is_some() {
            return; // Resume the same item, not a second public start.
        }
        if let Some(search) = &self.blocks[pos].search {
            for block in &search.blocks {
                messages_out::whole_block(out, self.next_index, block);
                self.next_index += 1;
            }
            self.blocks[pos].wired = true;
            return;
        }
        if !matches!(self.phase_delivery, PhaseDelivery::IndexedReturn)
            || self.blocks[pos].kind != BlockKind::Text
        {
            self.open_pos = Some(pos);
        }
        let index = self.next_index;
        self.next_index += 1;
        self.blocks[pos].wire_index = Some(index);
        self.blocks[pos].wired = true;
        if self.blocks[pos].kind == BlockKind::ToolUse {
            self.announced_tool_ids
                .push(self.blocks[pos].tool_id.clone());
        }
        let block = &mut self.blocks[pos];
        let content_block = match block.kind {
            BlockKind::Text => {
                let mut start = block.text_block("");
                if matches!(self.phase_delivery, PhaseDelivery::Client(Some(_)))
                    && block.phase.is_none()
                {
                    let id = ulid::Ulid::new();
                    block.phase_segments.push(PhaseSegment {
                        id,
                        wire_index: index,
                        bytes: block.emitted..block.emitted,
                    });
                    start[super::responses_request::PHASE_FIELD] = json!(format!("ref:{id}"));
                }
                start
            }
            BlockKind::Thinking => messages_out::thinking("", Some("")),
            BlockKind::ToolUse => {
                messages_out::tool_use(&block.tool_id, &block.tool_name, json!({}))
            }
        };
        messages_out::block_start(out, index, content_block);
    }

    /// Emit only to the block's own live index. A block without one stays
    /// buffered until `flush_pending` gives it the wire.
    fn pump(&mut self, out: &mut Vec<u8>, pos: usize) {
        let Some(index) = self.blocks[pos].wire_index else {
            return;
        };
        let tail = self.blocks[pos].unemitted().to_string();
        if tail.is_empty() {
            return;
        }
        self.blocks[pos].emitted += tail.len();
        messages_out::block_delta(out, index, self.blocks[pos].kind.delta(&tail));
    }

    /// Flush and close whatever holds the single Messages wire slot.
    fn close_wire(&mut self, out: &mut Vec<u8>) {
        if let Some(pos) = self.open_pos {
            self.close_block(out, pos);
        }
    }

    fn close_block(&mut self, out: &mut Vec<u8>, pos: usize) {
        self.pump(out, pos);
        if let Some(index) = self.blocks[pos].wire_index.take() {
            // A confirmed no-argument call has no deltas. Spell its empty
            // object explicitly for clients that parse only partial_json.
            let block = &mut self.blocks[pos];
            if let Some(segment) = block
                .phase_segments
                .last_mut()
                .filter(|s| s.wire_index == index)
            {
                segment.bytes.end = block.emitted;
            }
            if block.kind == BlockKind::ToolUse && block.snapshot && block.tool_args.is_empty() {
                messages_out::block_delta(out, index, block.kind.delta("{}"));
            }
            // The signature closes its block, as on the Anthropic wire: once,
            // and only after every thinking delta.
            if !self.blocks[pos].signature.is_empty() && !self.blocks[pos].signature_sent {
                self.blocks[pos].signature_sent = true;
                messages_out::signature(out, index, &self.blocks[pos].signature);
            }
            let mut stop = json!({"type": "content_block_stop", "index": index});
            if matches!(self.phase_delivery, PhaseDelivery::IndexedReturn) {
                if let Some(phase) = &self.blocks[pos].phase {
                    stop[super::responses_request::PHASE_FIELD] = json!(phase);
                }
            }
            messages_out::event(out, &stop);
        }
        if self.open_pos == Some(pos) {
            self.open_pos = None;
        }
    }

    // A block start cannot be retracted or amended. Keep later blocks behind
    // an unresolved start so parallel calls and assistant text stay in order.
    fn awaiting_confirmation(&self, pos: usize) -> bool {
        // Starts form a prefix. Even after the alias is linked, a later
        // announcement cannot preempt the wire ahead of its queued sibling.
        if (pos > 0 && !self.blocks[pos - 1].wired)
            || self.blocks[pos].reserved()
            || self.items.text_before(self.blocks[pos].received)
        {
            return true;
        }
        let hold_text =
            self.phase_flavor.is_some() && matches!(self.phase_delivery, PhaseDelivery::Buffered);
        let unlinked = self.items.has_pending();
        (hold_text || self.confirmed_tools_only || unlinked)
            && self.blocks[..=pos].iter().rev().any(|b| {
                !b.wired
                    && match b.kind {
                        BlockKind::Text => hold_text && b.phase.is_none(),
                        BlockKind::ToolUse => {
                            unlinked || (self.confirmed_tools_only && b.state != BlockState::Done)
                        }
                        BlockKind::Thinking => false,
                    }
            })
    }

    /// Put `pos` on the wire if the slot is free, then emit its tail.
    fn wire_and_pump(&mut self, out: &mut Vec<u8>, pos: usize) {
        if self.open_pos.is_some_and(|i| {
            i != pos
                && self.blocks[i].kind == BlockKind::Text
                && self.blocks[i].state == BlockState::Done
        }) {
            self.close_wire(out);
        }
        if self.open_pos.is_none() && !self.awaiting_confirmation(pos) {
            self.start_wire(out, pos);
        }
        self.pump(out, pos);
    }

    /// A new announcement can preempt text or thinking, but never split one
    /// upstream call into two malformed Messages tool blocks.
    fn claim_wire(&mut self, out: &mut Vec<u8>, pos: usize) {
        if self.awaiting_confirmation(pos) {
            return;
        }
        if let Some(open) = self.open_pos {
            if open == pos {
                return;
            }
            if self.blocks[open].kind == BlockKind::ToolUse
                || (self.blocks[open].kind == BlockKind::Text
                    && self.blocks[open].text.is_empty()
                    && self.blocks[pos].kind == BlockKind::Text
                    && self.blocks[pos].text.is_empty())
            {
                // Don't split calls or reorder two still-empty message starts.
                return;
            }
            self.close_wire(out);
        }
        self.start_wire(out, pos);
    }

    fn ready_to_close(&self, block: &AggBlock) -> bool {
        // An ID-only close can still owe a text suffix, even when the phase
        // is known. Keep its index until the snapshot or the terminal drain.
        block.state == BlockState::Done
            && (block.kind != BlockKind::Text
                || (block.snapshot
                    && (!matches!(self.phase_delivery, PhaseDelivery::IndexedReturn)
                        || block.phase.is_some())))
    }

    /// The first block owed a start, more bytes or a deferred text stop.
    ///
    /// "Never wired" is load-bearing. A block whose whole payload is empty —
    /// an argument-less `function_call` buffered behind another live tool —
    /// has nothing to pump, so a bytes-only predicate skips it forever: it
    /// never reaches the stream while `into_message_json` still lists it,
    /// telling a non-streaming client about a tool call a streaming client
    /// never saw.
    fn next_pending(&self) -> Option<usize> {
        self.blocks.iter().position(|b| {
            !b.wired
                || !b.unemitted().is_empty()
                || (b.wire_index.is_some() && self.ready_to_close(b))
        })
    }

    /// Drain ready blocks in item order until the wire is occupied. Indexed
    /// text can stay open for more deltas or a phase without taking the slot.
    fn flush_pending(&mut self, out: &mut Vec<u8>) {
        if self.open_pos.is_some_and(|pos| {
            let block = &self.blocks[pos];
            block.state == BlockState::Done
                && (block.kind != BlockKind::ToolUse || !self.items.has_pending())
                && (block.kind != BlockKind::Text
                    || block.snapshot
                    || self.next_pending().is_some())
        }) {
            self.close_wire(out);
        }
        while self.open_pos.is_none() {
            let Some(pos) = self.next_pending() else {
                return;
            };
            if self.awaiting_confirmation(pos) {
                return;
            }
            self.start_wire(out, pos);
            if self.ready_to_close(&self.blocks[pos]) {
                self.close_block(out, pos);
            } else {
                self.pump(out, pos);
            }
        }
    }

    /// Terminal drain: every item's remaining payload reaches the wire and
    /// every opened block closes, before the `message_delta` tail.
    fn flush_all(&mut self, out: &mut Vec<u8>) {
        self.close_wire(out);
        // Terminal validation is complete. Closing a block cannot make an
        // earlier one pending, so visit each parked index exactly once.
        for pos in 0..self.blocks.len() {
            let b = &self.blocks[pos];
            if !b.wired || !b.unemitted().is_empty() || b.wire_index.is_some() {
                self.start_wire(out, pos);
                self.close_block(out, pos);
            }
        }
    }

    fn fail(&mut self, out: &mut Vec<u8>, message: &str) {
        self.fail_with(
            out,
            Failure {
                message: message.to_string(),
                rejected: false,
            },
        );
    }

    fn fail_with(&mut self, out: &mut Vec<u8>, failure: Failure) {
        if self.finished || self.error.is_some() {
            return;
        }
        // `out` belongs to one upstream event. A terminal may have staged
        // several recovered calls before a later item failed validation. Never
        // publish their block stops alongside the error.
        out.clear();
        let kind = if failure.rejected {
            "invalid_request_error"
        } else {
            "api_error"
        };
        messages_out::error(out, kind, &failure.message);
        // Stop delivery now, but the upstream may still report billable usage.
        self.error = Some(failure);
    }

    /// Fold the `usage` of one terminal upstream response (`completed`,
    /// `incomplete` or `failed` — a failed or cut-short turn still burned the
    /// tokens it reports, and the native passthrough books them the same way,
    /// `crate::proxy::sse::extract_usage`). Runs before the terminal is
    /// handled, so a turn that ends in an error keeps its usage. A converter
    /// that already finished ignores later terminals.
    fn record_usage(&mut self, response: Option<&Value>) {
        if self.finished {
            return;
        }
        let Some(response) = response else { return };
        self.usage.observe_response_model(self.tag, response);
        if let Some(usage) = response.get("usage").filter(|u| u.is_object()) {
            self.raw_usage = Some(usage.clone());
            self.usage = StreamUsage {
                served_model: self.usage.served_model.take(),
                ..responses_usage(usage, self.tag)
            };
        }
    }

    /// Terminal Anthropic tail (`message_delta` + `message_stop`) for one
    /// upstream response. Its `usage` is already folded by
    /// [`Self::record_usage`]. `forced_stop` overrides the
    /// derived stop reason — [`Self::incomplete`] uses it so an output-cap
    /// hit reports `max_tokens` even when the turn also produced tool calls.
    /// Applying it HERE (the single place a stop reason is chosen) is what
    /// keeps the streamed `message_delta` and the non-stream aggregate from
    /// ever disagreeing.
    fn complete(&mut self, out: &mut Vec<u8>, forced_stop: Option<&str>) {
        if self.finished {
            return;
        }
        if self.items.has_pending()
            && (forced_stop.is_none() || !self.items.discard_unfinished(&self.blocks))
        {
            self.fail(out, "unlinked tool arguments");
            return;
        }
        self.ensure_started(out);
        match forced_stop {
            // The upstream itself called this turn COMPLETE, so nothing
            // truncated it: arguments that are not a runnable object mean the
            // protocol was violated. Dropping the block here would ship a
            // `stop_reason: "tool_use"` turn with the tool silently missing —
            // a lie about a finished response — so the whole response fails,
            // identically on both legs.
            None => {
                if let Some(pos) = self.blocks.iter().position(|b| {
                    b.kind == BlockKind::ToolUse
                        && (b.state == BlockState::Interrupted
                            || !tool_args_executable(&b.tool_args))
                }) {
                    let tool = self.blocks[pos].tool_name.clone();
                    self.fail(
                        out,
                        &format!(
                            "upstream tool call {tool:?} sent malformed arguments \
                             (not a JSON object)"
                        ),
                    );
                    return;
                }
            }
            Some(_) if self.confirmed_tools_only => {
                // Close by the original position before removing any blocks.
                // No unconfirmed tool has a wire index on this path.
                self.close_wire(out);
                self.blocks
                    .retain(|b| b.kind != BlockKind::ToolUse || b.state == BlockState::Done);
            }
            // Other clients can already have partial argument deltas.
            Some(_) => self.mark_interrupted_tools(),
        }
        self.flush_all(out);
        // Publish only after validating the whole turn, before the caller can
        // see message_stop. A rejected snapshot must never seed a replay.
        if let PhaseDelivery::Client(Some(session)) = &self.phase_delivery {
            for block in &self.blocks {
                if let Some(phase) = &block.phase {
                    for segment in &block.phase_segments {
                        session.remember(segment.id, &block.text[segment.bytes.clone()], phase);
                    }
                }
            }
        }
        let stop_reason = match forced_stop {
            Some(reason) => reason,
            None if self.saw_tool_use => "tool_use",
            None if self.saw_refusal => "refusal",
            None => "end_turn",
        };
        self.stop_reason = Some(stop_reason.to_string());
        let mut usage = self.usage().message_usage(self.endpoint);
        // Only the internal Grok → Messages → Responses leg needs this
        // breakdown. Reasoning already contributes to the output total.
        if self.endpoint == crate::tui::Endpoint::OpenAi && self.tag == "grok" {
            if let Some(raw) = &self.raw_usage {
                for (field, path) in [
                    (
                        "llmux_reasoning_tokens",
                        "/output_tokens_details/reasoning_tokens",
                    ),
                    ("llmux_total_tokens", "/total_tokens"),
                ] {
                    if let Some(n) = raw.pointer(path).and_then(Value::as_u64) {
                        usage[field] = json!(n);
                    }
                }
            }
        }
        let safeguards = self.safeguards_requested.then(|| {
            unavailable_safeguard_results(self.announced_tool_ids.iter().map(String::as_str))
        });
        messages_out::message_end(out, stop_reason, safeguards, usage);
        self.finished = true;
    }

    /// Terminal handling for an upstream response whose `status` is
    /// `incomplete`; the API reports WHY in `incomplete_details.reason`.
    ///
    /// `max_output_tokens` is exactly Anthropic's `stop_reason: "max_tokens"`
    /// — the turn ended for a known, benign reason and the usage it carries is
    /// real, so it ends the stream cleanly (and is NOT scored as a provider
    /// failure). Every other reason (today only `content_filter`) has no
    /// faithful Anthropic stop reason: reporting it as a finished turn would
    /// present a censored or aborted response as a complete one, so it becomes
    /// an error naming the reason. An unrecognized future reason takes the same
    /// path — unknown means error, never a synthesized success.
    fn incomplete(&mut self, out: &mut Vec<u8>, response: Option<&Value>) {
        let reason = response
            .and_then(|r| r.get("incomplete_details"))
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str);
        match reason {
            Some("max_output_tokens" | "model_context_window_exceeded") => {
                match self.reconcile_output(out, response, true) {
                    Ok(()) => self.complete(out, Some("max_tokens")),
                    Err(message) => self.fail(out, message),
                }
            }
            Some(other) => self.fail(out, &format!("upstream response incomplete: {other}")),
            None => self.fail(out, "upstream response incomplete: reason missing"),
        }
    }

    /// A parseable prefix is not a completion signal. Mark unfinished calls
    /// in the buffer before flushing, including those behind another tool.
    /// An explicitly completed no-argument call stays runnable.
    fn mark_interrupted_tools(&mut self) {
        for block in &mut self.blocks {
            if block.kind == BlockKind::ToolUse
                && block.state != BlockState::Done
                && (block.tool_args.is_empty()
                    || serde_json::from_str::<Value>(&block.tool_args).is_ok())
            {
                block.tool_args.push_str(TRUNCATION_MARKER);
            }
        }
    }

    /// The Anthropic `input` for a tool block, or `None` when the block must
    /// not be surfaced to the client as a runnable call at all.
    fn aggregate_tool_input(block: &AggBlock) -> Option<Value> {
        if block.tool_args.is_empty() {
            // Upstream closed the item with no arguments: a genuine no-arg
            // call. An INTERRUPTED call never reaches here with an empty
            // buffer — the capped path put a truncation marker in it first, so
            // it falls through to the parse below and is refused.
            return Some(json!({}));
        }
        match serde_json::from_str::<Value>(&block.tool_args) {
            Ok(input) if input.is_object() => Some(input),
            _ => None,
        }
    }

    /// Build the single (non-streaming) Anthropic Messages response from the
    /// fully consumed stream. `None` when the upstream reported an error —
    /// callers should surface [`Self::error_message`] instead.
    pub fn into_message_json(self) -> Option<Value> {
        if self.error.is_some() {
            return None;
        }
        let whole = |block: &AggBlock| match block.kind {
            BlockKind::Text => {
                (!block.text.is_empty() || !block.snapshot).then(|| block.text_block(&block.text))
            }
            BlockKind::Thinking => {
                let signature = Some(block.signature.as_str()).filter(|s| !s.is_empty());
                Some(messages_out::thinking(&block.text, signature))
            }
            BlockKind::ToolUse => {
                // Reaching here on a NORMAL completion means the arguments
                // already passed `tool_args_executable` in `complete` — a
                // malformed one failed the whole response. So the only
                // drops here are interrupted calls on a capped turn, which
                // must never be surfaced as runnable. (The streaming leg
                // cannot retract what it already sent, so this is the one
                // place the two legs differ in CONTENT — never in
                // `stop_reason`.)
                let Some(input) = Self::aggregate_tool_input(block) else {
                    tracing::warn!(
                        provider = self.tag,
                        tool = %block.tool_name,
                        arg_bytes = block.tool_args.len(),
                        "dropping non-executable tool call from the aggregate"
                    );
                    return None;
                };
                Some(messages_out::tool_use(
                    &block.tool_id,
                    &block.tool_name,
                    input,
                ))
            }
        };
        let content: Vec<Value> = self
            .blocks
            .iter()
            .flat_map(|block| match &block.search {
                Some(search) => search.blocks.clone(),
                None => whole(block).into_iter().collect(),
            })
            .collect();
        // Keyed by the tool uses actually in `content`: a capped turn's
        // dropped calls are not in the aggregate, so they are not keyed.
        let safeguard_results = self.safeguards_requested.then(|| {
            unavailable_safeguard_results(
                content
                    .iter()
                    .filter(|b| b["type"] == "tool_use")
                    .filter_map(|b| b["id"].as_str()),
            )
        });
        let id = if self.message_id.is_empty() {
            messages_out::message_id(self.tag)
        } else {
            self.message_id.clone()
        };
        let mut message = messages_out::message(
            &id,
            self.client_facing_model(),
            content,
            Some(self.stop_reason.as_deref().unwrap_or("end_turn")),
            self.usage().message_usage(self.endpoint),
        );
        if let Some(results) = safeguard_results {
            message["safeguard_results"] = results;
        }
        Some(message)
    }

    /// Upstream error message, when the stream ended in `response.failed` /
    /// `error`.
    pub fn error_message(&self) -> Option<&str> {
        self.error.as_ref().map(|f| f.message.as_str())
    }

    /// Claude Code compacts a full conversation on a refused request, but
    /// resends a server error: 2.1.357 sent the same prompt 11 times in 140
    /// seconds, on every later turn too (local mock, 2026-12-23).
    pub(crate) fn rejected(&self) -> bool {
        self.error.as_ref().is_some_and(|f| f.rejected)
    }

    /// Verbatim upstream `usage` object captured at the terminal event
    /// (`response.completed` / `incomplete` / `failed`), for the codex trace.
    /// `None` until a terminal carrying `usage` has been folded.
    pub fn raw_usage(&self) -> Option<&Value> {
        self.raw_usage.as_ref()
    }

    /// Count of real upstream SSE events parsed so far (keepalives, `[DONE]`,
    /// and unparseable lines excluded).
    pub fn events_seen(&self) -> u64 {
        self.events_seen
    }
}

/// A refusal is assistant text under another key. Renaming it before routing
/// gives it the same address, snapshot and replay rules as any other text.
fn refusal_as_text(event: &mut Value) -> bool {
    fn rename_part(part: &mut Value) -> bool {
        if part["type"] != "refusal" {
            return false;
        }
        let text = part["refusal"].take();
        *part = json!({"type": "output_text", "text": text});
        true
    }
    fn rename_item(item: &mut Value) -> bool {
        let parts = item.get_mut("content").and_then(Value::as_array_mut);
        parts
            .into_iter()
            .flatten()
            .fold(false, |seen, part| rename_part(part) | seen)
    }
    let mut seen = false;
    if let Some(text) = event.get_mut("refusal").map(Value::take) {
        event["text"] = text;
        seen = true;
    }
    if let Some(part) = event.get_mut("part") {
        seen |= rename_part(part);
    }
    if let Some(item) = event.get_mut("item") {
        seen |= rename_item(item);
    }
    let output = event
        .pointer_mut("/response/output")
        .and_then(Value::as_array_mut);
    for item in output.into_iter().flatten() {
        seen |= rename_item(item);
    }
    seen
}

impl SseTransform for ResponsesSseConverter {
    fn on_event(&mut self, event: &str) -> Vec<u8> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        let Some(data) = event_data(event) else {
            return out; // comment/keepalive lines
        };
        if data.trim().is_empty() {
            return out;
        }
        if data.trim() == "[DONE]" {
            self.fail(&mut out, "upstream ended before a terminal response");
            return out;
        }
        let event_name = || crate::proxy::sse::event_name(event);
        let Ok(mut value) = serde_json::from_str::<Value>(data.trim()) else {
            // Only an explicitly named heartbeat can carry arbitrary bytes mid-turn.
            let name = event_name().unwrap_or_default();
            if !matches!(name, "ping" | "heartbeat")
                && (self.started || name.starts_with("response."))
            {
                self.fail(&mut out, "malformed upstream SSE payload");
            }
            return out;
        };
        // One real upstream event parsed (keepalives / [DONE] / unparseable
        // lines already returned above) — surfaced in the codex trace.
        self.events_seen += 1;
        let refusal = refusal_as_text(&mut value);
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .or_else(event_name)
            .unwrap_or_default();
        self.saw_refusal |= refusal || event_type.starts_with("response.refusal.");
        let event_type = match event_type {
            "response.completed" | "response.incomplete"
                if crate::proxy::sse::response_failed(&value["response"]) =>
            {
                "response.failed"
            }
            "response.refusal.delta" => "response.output_text.delta",
            "response.refusal.done" => "response.output_text.done",
            kind => kind,
        };

        self.boundary.observe(event_type, &value);
        let terminal = matches!(
            event_type,
            "response.completed" | "response.incomplete" | "response.failed"
        );
        if terminal {
            self.record_usage(value.get("response"));
        }
        if self.error.is_some() {
            self.finished = terminal;
            return out;
        }
        match event_type {
            "response.created" => {
                if let Some(id) = value
                    .get("response")
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                {
                    self.message_id = id.to_string();
                }
                self.usage
                    .observe_response_model(self.tag, &value["response"]);
                // Both client formats use the creation stamp verbatim, even
                // when a different model is ultimately booked for this turn.
                if let Some(m) = value["response"]["model"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                {
                    self.model = m.to_string();
                }
                self.ensure_started(&mut out);
            }
            "response.completed" => {
                let response = value.get("response");
                if response.is_some_and(|r| !r.is_object()) {
                    self.fail(&mut out, "response.completed carried an invalid response");
                } else if response
                    .and_then(|r| r.get("status"))
                    .and_then(Value::as_str)
                    == Some("incomplete")
                {
                    self.incomplete(&mut out, response);
                } else if let Err(message) = self.terminal_output(&mut out, response) {
                    self.fail(&mut out, message);
                } else {
                    self.complete(&mut out, None);
                }
            }
            "response.incomplete" => self.incomplete(&mut out, value.get("response")),
            "response.failed" => match Failure::read(&value["response"]) {
                Some(failure) => self.fail_with(&mut out, failure),
                None => self.fail(&mut out, "upstream response failed"),
            },
            "error" => match Failure::read(&value) {
                Some(failure) => self.fail_with(&mut out, failure),
                None => self.fail(&mut out, "upstream error"),
            },
            _ => {
                let had_pending = self.items.has_pending();
                if let Err(message) = self.output_event(&mut out, event_type, &value) {
                    self.fail(&mut out, message);
                } else if had_pending && !self.items.has_pending() {
                    // Linking addresses can replay a queued item close. Release
                    // it only after validating the linking event's own payload.
                    self.flush_pending(&mut out);
                }
            }
        }
        self.finished = terminal;
        out
    }

    fn on_unconfirmed(&mut self, event: &str, reason: Unconfirmed) -> Vec<u8> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        let value = event_json(event);
        if reason == Unconfirmed::Eof && value.as_ref().is_some_and(|v| self.boundary.allows_eof(v))
        {
            return self.on_event(event);
        }
        // A readable terminal can still be billed. Do not run item or delta
        // reconciliation on unconfirmed data, even if its JSON parses.
        self.fail(&mut out, "invalid or interrupted upstream response");
        if let Some(v) = value {
            let kind = v["type"]
                .as_str()
                .or_else(|| crate::proxy::sse::event_name(event));
            if matches!(
                kind,
                Some("response.completed" | "response.incomplete" | "response.failed")
            ) {
                self.record_usage(v.get("response"));
                self.finished = true;
            }
        }
        out
    }

    fn done(&self) -> bool {
        self.finished
    }

    fn on_end(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.finished {
            // Never-started covers a 2xx whose body was not SSE at all
            // (e.g. a plain JSON document): the relay trusts every 2xx to
            // be a stream, so the converter must terminate it with a clean
            // Anthropic error event rather than ending silently.
            if self.started {
                self.fail(&mut out, "upstream stream ended before response.completed");
            } else {
                let message = format!("{} upstream returned no SSE events", self.tag);
                self.fail(&mut out, &message);
            }
        }
        out
    }

    fn usage(&self) -> StreamUsage {
        // xAI sends its own count with every answer. OpenAI bills the searches,
        // not the pages that the model opens.
        let searches = self.blocks.iter().filter_map(|block| block.search.as_ref());
        let listed = searches.filter(|search| search.completed && !search.blocks.is_empty());
        let usage = self.raw_usage.as_ref();
        let counted = usage.and_then(|usage| usage["num_server_side_tools_used"].as_u64());
        let billed = counted.unwrap_or(listed.count() as u64);
        StreamUsage {
            web_search_requests: (billed > 0).then_some(billed),
            ..self.usage.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 200 without a stream is an error of the backend that sent it.
    #[test]
    fn a_body_without_events_names_its_backend() {
        for tag in ["codex", "grok"] {
            let mut converter = ResponsesSseConverter::new().with_tag(tag);
            assert!(converter.on_event("{\"detail\":\"no stream\"}").is_empty());
            let out = String::from_utf8(converter.on_end()).unwrap();
            let named = format!("{tag} upstream returned no SSE events");
            assert!(out.contains(&named), "{out}");
        }
    }

    // ---- count_tokens estimate ----

    #[test]
    fn estimate_input_tokens_counts_serialized_tool_schemas() {
        // Hand-derived (docs/responses-compatibility/trace.md, T1 worked
        // example): system "abcd" = 4 chars; the message's string VALUES
        // "user" + "efghijkl" = 12; tools serialized as `[{"name":"ls"}]` =
        // 15. 31 / 4 = 7. Ignoring `tools` (the bug) yields 4.
        let body = json!({
            "system": "abcd",
            "messages": [{"role": "user", "content": "efghijkl"}],
            "tools": [{"name": "ls"}],
        });
        assert_eq!(estimate_input_tokens(&body), 7);
    }

    #[test]
    fn estimate_input_tokens_counts_tool_property_names() {
        // Both schemas carry IDENTICAL string values ("t", "object",
        // "string"); they differ only in a property NAME, which is an object
        // KEY and therefore invisible to the string-values-only atom. The
        // name grows from 1 to 21 characters — exactly 20 more characters,
        // 5 more tokens — and a schema's property names are real prompt
        // tokens the user pays for.
        let short = json!({"tools": [{"name": "t", "input_schema":
            {"type": "object", "properties": {"a": {"type": "string"}}}}]});
        let long = json!({"tools": [{"name": "t", "input_schema":
            {"type": "object", "properties": {"abcdefghijklmnopqrstu": {"type": "string"}}}}]});
        assert_eq!(
            estimate_input_tokens(&long) - estimate_input_tokens(&short),
            5,
            "20 characters of property name = 5 tokens"
        );
    }

    /// A `signature` is opaque ciphertext, not prompt text: an llmux
    /// reasoning signature (~8K chars for a few dozen tokens) must not inflate
    /// the estimate.
    #[test]
    fn estimate_input_tokens_skips_signatures() {
        let bare = json!({"messages": [
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "abcd"}]},
        ]});
        let mut signed = bare.clone();
        signed["messages"][0]["content"][0]["signature"] =
            json!(format!("llmux-rs1:codex:{}", "g".repeat(8000)));
        assert_eq!(estimate_input_tokens(&signed), estimate_input_tokens(&bare));
        // A tool argument that happens to be named `signature` is input —
        // even inside a value shaped like a thinking block.
        let tool = |input: Value| {
            json!({"messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "t", "name": "sign", "input": input},
            ]}]})
        };
        let empty = estimate_input_tokens(&tool(json!({})));
        for input in [
            json!({"signature": "x".repeat(4000)}),
            json!({"type": "thinking", "signature": "x".repeat(4000)}),
            json!({"nested": {"type": "thinking", "signature": "x".repeat(4000)}}),
        ] {
            assert!(
                estimate_input_tokens(&tool(input.clone())) >= empty + 1000,
                "{input}"
            );
        }
        assert_eq!(
            estimate_messages_tokens(&signed["messages"]),
            estimate_messages_tokens(&bare["messages"])
        );
    }

    /// The prefix key over a translated body: UUID-shaped; the same for every
    /// request with the same upstream tools (any instructions or input);
    /// different for another tool set; keyed by `instructions` without tools.
    #[test]
    fn prefix_cache_key_follows_the_shared_prefix() {
        let tool = |name: &str| json!({"type": "function", "name": name, "parameters": {}});
        let body = |tools: Value, instructions: &str, input: &str| json!({"tools": tools, "instructions": instructions, "input": [input]});
        let key = prefix_cache_key(&body(json!([tool("a"), tool("b")]), "main", "one"));
        assert_eq!(key.len(), 36);
        assert_eq!(key.matches('-').count(), 4);
        assert_eq!(&key[14..15], "8", "RFC 9562 version 8");
        assert_eq!(
            prefix_cache_key(&body(json!([tool("a"), tool("b")]), "persona", "two")),
            key
        );
        assert_ne!(
            prefix_cache_key(&body(json!([tool("a")]), "main", "one")),
            key
        );
        let no_tools = |instructions: &str| {
            prefix_cache_key(&json!({"instructions": instructions, "input": []}))
        };
        assert_eq!(
            no_tools("s1"),
            prefix_cache_key(&body(json!([]), "s1", "x"))
        );
        assert_ne!(no_tools("s1"), no_tools("s2"));
        assert_ne!(no_tools("s1"), key);
    }

    #[test]
    fn requests_thinking_reads_the_thinking_type() {
        for (thinking, expected) in [
            (json!({"type": "adaptive"}), true),
            (json!({"type": "enabled", "budget_tokens": 1024}), true),
            (json!({"type": "disabled"}), false),
            (Value::Null, false),
        ] {
            assert_eq!(
                requests_thinking(&json!({"thinking": thinking})),
                expected,
                "{thinking}"
            );
        }
        assert!(!requests_thinking(&json!({})));
    }

    #[test]
    fn estimate_input_tokens_floor_and_toolless_bodies_unchanged() {
        // Regression: adding the tools term must not move the numbers that
        // tool-less callers already see.
        assert_eq!(estimate_input_tokens(&json!({})), 1, "floor of 1");
        let toolless = json!({
            "system": "abcd",
            "messages": [{"role": "user", "content": "efghijkl"}],
        });
        assert_eq!(estimate_input_tokens(&toolless), 4);
    }

    // ---- terminal output-limit semantics ----

    fn event(json: &Value) -> String {
        format!(
            "event: {}\ndata: {json}",
            json["type"].as_str().unwrap_or("message")
        )
    }

    #[test]
    fn grok_created_stamp_is_independent_of_the_metered_model() {
        let build = "grok-4.7-build";
        let fast = "grok-4.7-build-fast";
        for (created, terminal, metered) in [
            ("grok-4.7-builder", None, None),
            ("grok-3-mini", Some("grok-4.3"), Some("grok-4.3")),
            ("grok-4.3", Some("grok-4.30"), Some("grok-4.3")),
            (build, Some("grok-4.3[1m]"), Some(build)),
            (build, Some(fast), Some(fast)),
            ("Grok-4.7-Build", None, Some(build)),
        ] {
            let mut converter =
                ResponsesSseConverter::with_model("grok-4.7".into()).with_tag("grok");
            let start = converter.on_event(&event(
                &json!({"type":"response.created", "response":{"model":created}}),
            ));
            let start =
                crate::proxy::sse::event_json(std::str::from_utf8(&start).unwrap()).unwrap();
            converter.on_event(&event(&json!({"type":"response.completed", "response":{
                "model":terminal, "usage":{"input_tokens":1,"output_tokens":2}}})));
            assert_eq!(converter.usage().served_model.as_deref(), metered);
            assert_eq!(start["message"]["model"], created);
            assert_eq!(converter.into_message_json().unwrap()["model"], created);
        }
    }

    /// Feed a scripted upstream sequence through a fresh converter and split
    /// the emitted bytes back into `(event_type, data)` pairs.
    fn run(events: &[Value]) -> (ResponsesSseConverter, Vec<(String, Value)>) {
        run_with(ResponsesSseConverter::new(), events)
    }

    fn run_with(
        mut converter: ResponsesSseConverter,
        events: &[Value],
    ) -> (ResponsesSseConverter, Vec<(String, Value)>) {
        let mut emitted = Vec::new();
        for e in events {
            emitted.extend_from_slice(&converter.on_event(&event(e)));
        }
        emitted.extend_from_slice(&converter.on_end());
        (converter, parse_events(emitted))
    }

    fn parse_events(emitted: Vec<u8>) -> Vec<(String, Value)> {
        let text = String::from_utf8(emitted).expect("utf8");
        let mut parsed = Vec::new();
        for chunk in text.split("\n\n").filter(|c| !c.trim().is_empty()) {
            let mut event_type = String::new();
            let mut data = String::new();
            for line in chunk.lines() {
                if let Some(t) = line.strip_prefix("event: ") {
                    event_type = t.to_string();
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data = d.to_string();
                } else {
                    panic!("malformed SSE line: {line:?}");
                }
            }
            let value: Value = serde_json::from_str(&data).expect("data is json");
            parsed.push((event_type, value));
        }
        parsed
    }

    fn types(events: &[(String, Value)]) -> Vec<&str> {
        events.iter().map(|(t, _)| t.as_str()).collect()
    }

    fn find<'a>(events: &'a [(String, Value)], event_type: &str) -> &'a Value {
        events
            .iter()
            .find(|(t, _)| t == event_type)
            .map(|(_, v)| v)
            .unwrap_or_else(|| panic!("no {event_type} in {:?}", types(events)))
    }

    /// The full `usage` object a terminal Responses event carries (every
    /// field the API documents, so nothing downstream reads an absent one).
    /// The output split is the live grok cap-16 measurement — 302 output
    /// tokens of which 286 are reasoning — because that is the shape where
    /// "which number is the output count" actually bites.
    fn usage_fixture() -> Value {
        json!({
            "input_tokens": 120,
            "input_tokens_details": {"cached_tokens": 64},
            "output_tokens": 302,
            "output_tokens_details": {"reasoning_tokens": 286},
            "total_tokens": 422,
        })
    }

    /// A complete `response.incomplete` envelope; `reason: None` omits
    /// `incomplete_details` entirely (the missing-discriminator case).
    fn incomplete_event(reason: Option<&str>) -> Value {
        let mut response = json!({
            "id": "resp_cap",
            "object": "response",
            "status": "incomplete",
            "model": "gpt-5.5",
            "output": [],
            "usage": usage_fixture(),
        });
        if let Some(reason) = reason {
            response["incomplete_details"] = json!({"reason": reason});
        }
        json!({
            "type": "response.incomplete",
            "sequence_number": 9,
            "response": response,
        })
    }

    #[test]
    fn response_incomplete_max_output_tokens_stops_cleanly() {
        let (converter, events) = run(&[
            json!({"type": "response.created",
                   "response": {"id": "resp_cap", "model": "gpt-5.5"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "half a sen"}),
            incomplete_event(Some("max_output_tokens")),
        ]);
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ],
            "hitting the output cap is a clean end, never an `error` event"
        );
        assert_eq!(
            find(&events, "message_delta")["delta"]["stop_reason"],
            "max_tokens"
        );
        assert!(
            converter.error_message().is_none(),
            "a cap hit must not be scored as a provider failure"
        );
        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(
            message["stop_reason"], "max_tokens",
            "the aggregate reports the same reason as the stream"
        );
        assert_eq!(message["content"][0]["text"], "half a sen");
    }

    #[test]
    fn incomplete_max_tokens_overrides_tool_use_stop_reason() {
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "resp_cap"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "function_call", "call_id": "c1", "name": "save",
                            "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "delta": "{\"v\":42}"}),
            json!({"type": "response.output_item.done",
                   "item": {"type": "function_call", "call_id": "c1", "name": "save",
                            "status":"completed", "arguments": "{\"v\":42}"}}),
            incomplete_event(Some("max_output_tokens")),
        ]);
        assert_eq!(
            find(&events, "message_delta")["delta"]["stop_reason"],
            "max_tokens",
            "the cap outranks saw_tool_use"
        );
        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(message["stop_reason"], "max_tokens");
        assert_eq!(
            message["content"][0]["input"]["v"], 42,
            "a tool call that DID finish before the cap still aggregates"
        );
    }

    /// #278 review: the codex backend answers `service_tier: "default"` on
    /// the terminal event even for a request sent with `priority` (raw-io
    /// capture of 3,272 such requests, 2026-09-08 / 2026-09-10), so the
    /// translate path never lets the response tier override the requested
    /// one.
    #[test]
    fn the_translate_path_ignores_the_codex_service_tier() {
        for tier in [json!("priority"), json!("default"), Value::Null] {
            let mut event = incomplete_event(Some("max_output_tokens"));
            event["response"]["service_tier"] = tier.clone();
            let (converter, _) = run(&[
                json!({"type": "response.created", "response": {"id": "resp_cap"}}),
                event,
            ]);
            assert_eq!(converter.usage().served_fast, None, "{tier}");
        }
    }

    #[test]
    fn a_refused_request_is_not_reported_as_a_server_error() {
        let created = json!({"type": "response.created", "response": {"id": "r"}});
        for (code, kind) in [
            ("context_length_exceeded", "invalid_request_error"),
            ("cyber_policy", "invalid_request_error"),
            ("audio_too_large", "invalid_request_error"),
            ("insufficient_quota", "api_error"),
            ("server_is_overloaded", "api_error"),
        ] {
            let error = json!({"code": code, "message": "why"});
            for terminal in [
                json!({"type": "response.failed", "response": {"id": "r", "error": error}}),
                json!({"type": "error", "error": error}),
            ] {
                let (converter, events) = run(&[created.clone(), terminal]);
                assert_eq!(types(&events), ["message_start", "error"], "{error}");
                assert_eq!(
                    events[1].1["error"],
                    json!({"type": kind, "message": "why"})
                );
                assert_eq!(converter.rejected(), kind == "invalid_request_error");
            }
        }
    }

    #[test]
    fn a_refusal_code_without_a_message_is_still_a_refusal() {
        for (code, message) in [
            (
                "context_length_exceeded",
                "The input exceeds the context window of this model.",
            ),
            ("bio_policy", "bio_policy"),
        ] {
            let failed = json!({"type": "response.failed", "response": {"error": {"code": code}}});
            let (converter, events) = run(&[failed]);
            assert_eq!(
                events[0].1["error"],
                json!({"type": "invalid_request_error", "message": message})
            );
            assert!(converter.rejected());
        }
    }

    #[test]
    fn translated_failure_keeps_only_the_first_terminal_measurement() {
        let mut c = ResponsesSseConverter::new();
        let failed = c.on_event(&event(&json!({"type":"error","message":"failed"})));
        assert_eq!(c.error_message(), Some("failed"));
        assert!(!failed.is_empty());
        // SSE uses the last event field when the JSON has no type.
        let terminal = "event: ping\nevent:response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":23}}}";
        assert!(c.on_event(terminal).is_empty());
        assert!(c
            .on_event(&event(&incomplete_event(Some("max_output_tokens"))))
            .is_empty());
        assert_eq!(c.usage().input_tokens, Some(23));
        assert_eq!(c.usage().output_tokens, None);
        assert!(c.into_message_json().is_none());
    }

    #[test]
    fn wire_accounting_sparse_cache_usage_survives_messages_translation() {
        for (raw, expected) in [
            (
                json!({"input_tokens":null,"output_tokens":10,"input_tokens_details":{
                    "cached_tokens":null,"cache_write_tokens":7000,
                    "cache_write_tokens_details":{"ttl_12h_tokens":9000}
                }}),
                json!({"cache_creation_input_tokens":7000,"output_tokens":10}),
            ),
            (
                json!({"input_tokens_details":{"cached_tokens":90,"cache_write_tokens":0}}),
                json!({"cache_read_input_tokens":90,"cache_creation_input_tokens":0}),
            ),
        ] {
            let (converter, events) = run(&[
                json!({"type":"response.created","response":{"id":"r"}}),
                json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[],"usage":raw}}),
            ]);
            assert_eq!(converter.raw_usage(), Some(&raw));
            let observed = converter.usage();
            assert_eq!(observed.input_tokens, None);
            assert_eq!(observed.output_tokens, raw["output_tokens"].as_u64());
            let mut wire = expected;
            wire["input_tokens"] = json!(0);
            wire["output_tokens"] = json!(observed.output_tokens.unwrap_or(0));
            assert_eq!(find(&events, "message_delta")["usage"], wire);
            assert_eq!(converter.into_message_json().unwrap()["usage"], wire);
        }
    }

    #[test]
    fn incomplete_retains_upstream_usage() {
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "resp_cap"}}),
            incomplete_event(Some("max_output_tokens")),
        ]);
        let usage = &find(&events, "message_delta")["usage"];
        // input_tokens is the FRESH count: 120 cache-inclusive − 64 cached.
        assert_eq!(usage["input_tokens"], 56);
        assert_eq!(usage["cache_read_input_tokens"], 64);
        // `output_tokens` is already the SUM (302 = 16 visible + 286
        // reasoning on the live cap-16 capture); the reasoning split is
        // reporting detail, never something to subtract.
        assert_eq!(usage["output_tokens"], 302);
        assert_eq!(
            converter.usage(),
            StreamUsage {
                input_tokens: Some(56),
                output_tokens: Some(302),
                cache_read_input_tokens: Some(64),
                cache_creation_input_tokens: None,
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: Some("gpt-5.5".into()),
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            },
            "a capped turn still bills the tokens it really burned"
        );
        assert_eq!(
            converter.raw_usage(),
            Some(&usage_fixture()),
            "the trace keeps the verbatim splits on the capped path too"
        );
    }

    #[test]
    fn failed_and_incomplete_streams_keep_the_usage_they_report() {
        // `response.failed` and a non-cap `response.incomplete` still carry
        // the tokens the upstream burned; the turn fails, the usage is real.
        // Same for a `response.completed` that fails our own tool-argument
        // check. The native passthrough already books these (sse.rs).
        let fixture = StreamUsage {
            input_tokens: Some(56),
            output_tokens: Some(302),
            cache_read_input_tokens: Some(64),
            cache_creation_input_tokens: None,
            cache_creation_extended: None,
            web_search_requests: None,
            sub_usage: Vec::new(),
            served_model: None,
            unbilled_refusal: false,
            served_fast: None,
            us_inference: false,
            sub_speeds: Vec::new(),
        };
        let failed = json!({"type": "response.failed", "response": {
            "error": {"message": "boom"}, "usage": usage_fixture()}});
        let malformed_tool = vec![
            json!({"type": "response.output_item.added",
                   "item": {"type": "function_call", "call_id": "c1", "name": "save",
                            "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "delta": "[1]"}),
            json!({"type": "response.completed",
                   "response": {"usage": usage_fixture()}}),
        ];
        for (label, tail) in [
            ("failed", vec![failed]),
            (
                "content_filter",
                vec![incomplete_event(Some("content_filter"))],
            ),
            ("reason missing", vec![incomplete_event(None)]),
            ("malformed tool args", malformed_tool),
        ] {
            let mut stream = vec![json!({"type": "response.created", "response": {"id": "r"}})];
            stream.extend(tail);
            let (converter, _) = run(&stream);
            assert!(
                converter.error_message().is_some(),
                "{label}: still an error"
            );
            let mut expected = fixture.clone();
            if matches!(label, "content_filter" | "reason missing") {
                expected.served_model = Some("gpt-5.5".into());
            }
            assert_eq!(converter.usage(), expected, "{label}");
            assert_eq!(
                converter.raw_usage(),
                Some(&usage_fixture()),
                "{label}: the trace keeps the verbatim usage"
            );
        }
    }

    #[test]
    fn completed_event_with_incomplete_status_uses_incomplete_contract() {
        // Some backends deliver the terminal envelope as `response.completed`
        // while the response itself says `status: "incomplete"`. The status is
        // the truth.
        let mut completed = incomplete_event(Some("max_output_tokens"));
        completed["type"] = json!("response.completed");
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "resp_cap"}}),
            completed,
        ]);
        assert_eq!(
            find(&events, "message_delta")["delta"]["stop_reason"],
            "max_tokens",
            "`status: incomplete` outranks the `response.completed` envelope"
        );
        assert!(converter.into_message_json().is_some());
    }

    #[test]
    fn unknown_incomplete_reason_is_an_error_not_a_success() {
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "resp_cf"}}),
            incomplete_event(Some("content_filter")),
        ]);
        assert_eq!(types(&events), vec!["message_start", "error"]);
        assert_eq!(events[1].1["error"]["type"], "api_error");
        let message = converter
            .error_message()
            .expect("error message")
            .to_string();
        assert_eq!(events[1].1["error"]["message"], message);
        assert!(
            message.contains("content_filter"),
            "the operator must be able to read WHY from the error: {message:?}"
        );
        assert!(
            converter.into_message_json().is_none(),
            "a stop llmux cannot faithfully translate must not aggregate into a 200"
        );
    }

    #[test]
    fn incomplete_without_a_reason_is_an_error() {
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "resp_x"}}),
            incomplete_event(None),
        ]);
        assert_eq!(types(&events), vec!["message_start", "error"]);
        let message = converter
            .error_message()
            .expect("error message")
            .to_string();
        assert!(
            message.contains("incomplete") && message.contains("reason"),
            "a missing discriminator must say so, not borrow the truncation \
             message: {message:?}"
        );
        assert!(converter.into_message_json().is_none());
    }

    #[test]
    fn completed_null_response_cannot_publish_a_tool_call() {
        let flow = completed_with_tool_args(r#"{"x":1}"#);
        for provider in ["codex", "grok"] {
            for confirmed in [true, false] {
                for length in [3, 4] {
                    for bad in [Value::Null, json!(42), json!([]), json!("done")] {
                        let converter = ResponsesSseConverter::new()
                            .with_tag(provider)
                            .with_client_delivery(confirmed, None);
                        let mut items = flow[..length].to_vec();
                        items.push(json!({"type":"response.completed","response":bad}));
                        let (converter, events) = run_with(converter, &items);
                        let kinds = types(&events);
                        assert_eq!(
                            kinds.last(),
                            Some(&"error"),
                            "{provider} {confirmed} {length} {bad}"
                        );
                        assert!(
                            !kinds.contains(&"message_stop")
                                && !kinds.contains(&"content_block_stop")
                        );
                        if confirmed {
                            assert!(streamed_tool_calls(&events).is_empty());
                        }
                        assert!(converter.into_message_json().is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn refusal_content_is_not_dropped_as_an_empty_message() {
        let text = "Cannot complete this request";
        let part = json!({"type":"refusal","refusal":text});
        let item = json!({"id":"msg","type":"message","role":"assistant","content":[part]});
        let terminal = json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[item],"usage":usage_fixture()}});
        for prefix in [
            vec![],
            vec![json!({"type":"response.output_item.added","output_index":0,"item":item})],
            vec![
                json!({"type":"response.refusal.delta","item_id":"msg","output_index":0,"content_index":0,"delta":"Cannot "}),
                json!({"type":"response.refusal.done","item_id":"msg","output_index":0,"content_index":0,"refusal":text}),
                json!({"type":"response.content_part.done","item_id":"msg","output_index":0,"content_index":0,"part":part}),
                json!({"type":"response.output_item.done","item":item,"output_index":0}),
            ],
        ] {
            for provider in ["codex", "grok"] {
                let mut events = prefix.clone();
                events.push(terminal.clone());
                let (converter, wire) =
                    run_with(ResponsesSseConverter::new().with_tag(provider), &events);
                assert_eq!(streamed_text(&wire), text);
                let message = converter.into_message_json().unwrap();
                assert_eq!(message["content"], json!([{"type":"text","text":text}]));
                assert_eq!(message["stop_reason"], "refusal");
            }
        }
    }

    #[test]
    fn context_window_exhaustion_is_an_incomplete_turn() {
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "resp_context"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"id": "msg_1", "type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                "output_index": 0, "delta": "partial"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"id": "msg_1", "type": "message", "role": "assistant",
                         "content": [{"type": "output_text", "text": "partial"}]}}),
            json!({"type": "response.completed", "response": {"id": "resp_context",
                "status": "incomplete", "incomplete_details": {"reason": "model_context_window_exceeded"},
                "usage": usage_fixture()}}),
        ]);
        assert_eq!(
            find(&events, "message_delta")["delta"]["stop_reason"],
            "max_tokens"
        );
        assert!(converter.into_message_json().is_some());
    }

    #[test]
    fn ordinary_completed_keeps_end_turn_and_tool_use() {
        // Regression: the widened stop-reason path must not touch normal
        // turns. `incomplete_details: null` rides on every successful
        // Responses payload, so the incomplete guard must key on `status`.
        let completed = json!({"type": "response.completed",
               "response": {"id": "r", "status": "completed",
                            "incomplete_details": null, "usage": usage_fixture()}});
        let (_, text_events) = run(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "hi"}),
            completed.clone(),
        ]);
        assert_eq!(
            find(&text_events, "message_delta")["delta"]["stop_reason"],
            "end_turn"
        );

        let (_, tool_events) = run(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "function_call", "call_id": "c1", "name": "save",
                            "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "delta": "{\"v\":1}"}),
            json!({"type": "response.output_item.done",
                   "item": {"type": "function_call", "call_id": "c1", "name": "save",
                            "arguments": "{\"v\":1}"}}),
            completed,
        ]);
        assert_eq!(
            find(&tool_events, "message_delta")["delta"]["stop_reason"],
            "tool_use"
        );
    }

    #[test]
    fn truncated_tool_arguments_never_become_an_executable_empty_input() {
        // The cap lands mid-argument JSON. Parsing `{"command":"rm -rf /tm`
        // fails, and `{}` in its place would be a syntactically valid, RUNNABLE
        // tool call with its arguments silently erased.
        let (converter, _) = run(&[
            json!({"type": "response.created", "response": {"id": "resp_cut"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "removing it now"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "function_call", "call_id": "c9", "name": "Bash",
                            "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta",
                   "delta": "{\"command\":\"rm -rf /tm"}),
            incomplete_event(Some("max_output_tokens")),
        ]);
        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(message["stop_reason"], "max_tokens");
        let content = message["content"].as_array().expect("content array");
        assert!(
            !content.iter().any(|b| b["type"] == "tool_use"),
            "a half-written tool call must never surface as a runnable call: {content:?}"
        );
        assert_eq!(content.len(), 1, "the text the model did produce survives");
        assert_eq!(content[0]["text"], "removing it now");
    }

    #[test]
    fn premature_done_stops_tool_delivery_but_not_usage_observation() {
        for started in [true, false] {
            let mut c = ResponsesSseConverter::new().with_client_delivery(true, None);
            if started {
                c.on_event(&event(
                    &json!({"type":"response.created","response":{"id":"r"}}),
                ));
            }
            let mut wire = c.on_event("data: [DONE]");
            wire.extend(c.on_event(&event(&json!({"type":"response.completed", "response":{
                "id":"r","status":"completed","usage":{"input_tokens":13,"output_tokens":7},
                "output":[{"type":"function_call","name":"inspect","call_id":"late","arguments":"{}","status":"completed"}]
            }}))));
            wire.extend(c.on_end());
            let text = String::from_utf8(wire).unwrap();
            assert!(!text.contains("late") && !text.contains("message_stop"));
            assert!(text.contains("event: error"));
            assert_eq!(c.usage().output_tokens, Some(7));
            assert!(c.into_message_json().is_none());
        }
    }

    #[test]
    fn completion_empty_frames_are_heartbeats_not_argument_data() {
        let mut c = ResponsesSseConverter::new();
        c.on_event(&event(
            &json!({"type":"response.created","response":{"id":"r"}}),
        ));
        for frame in ["data:", "data:  ", ": comment", "event: ping\ndata:"] {
            assert!(c.on_event(frame).is_empty(), "{frame:?}");
        }
        assert!(c.error_message().is_none());
        let broken = c.on_event("event: response.function_call_arguments.delta\ndata: {");
        assert!(String::from_utf8(broken).unwrap().contains("event: error"));
    }

    #[test]
    fn completion_named_heartbeats_keep_the_turn_open_for_tools() {
        let f = two_tool_calls();
        let mut c = ResponsesSseConverter::new().with_client_delivery(true, None);
        c.on_event(&event(&f[0]));
        for frame in ["event: ping\ndata: ping", "event:heartbeat\r\ndata: alive"] {
            assert!(c.on_event(frame).is_empty(), "{frame:?}");
        }
        assert_eq!(c.events_seen(), 1);
        let (c, events) = run_with(c, &f[1..]);
        assert_closed_blocks(&events);
        assert_eq!(streamed_tool_calls(&events).len(), 2);
        assert!(c.into_message_json().is_some());
    }

    #[test]
    fn completion_malformed_data_is_not_a_named_heartbeat() {
        for frame in [
            "data: ping",
            "event: response.function_call_arguments.done\ndata: ping",
            "event: response.output_item.done\ndata: {",
            "event: ping.more\ndata: ping",
            ": event: ping\ndata: ping",
            "event: ping\nevent: response.completed\ndata: {",
        ] {
            let mut c = ResponsesSseConverter::new().with_client_delivery(true, None);
            c.on_event(&event(&json!({"type":"response.created"})));
            assert!(
                String::from_utf8(c.on_event(frame))
                    .unwrap()
                    .contains("event: error"),
                "{frame:?}"
            );
            let (c, events) = run_with(c, &two_tool_calls());
            assert!(events.is_empty());
            assert!(c.into_message_json().is_none());
        }
    }

    #[test]
    fn argumentless_tool_call_still_aggregates_to_empty_input() {
        // Guard against over-correcting the rule above: a call whose upstream
        // `arguments` really is empty is a legitimate no-arg invocation.
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "function_call", "call_id": "c0", "name": "now",
                            "arguments": ""}}),
            json!({"type": "response.output_item.done",
                   "item": {"type": "function_call", "call_id": "c0", "name": "now",
                            "arguments": ""}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed", "usage": usage_fixture()}}),
        ]);
        assert_eq!(partial_json(&events, 0), "{}");
        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(message["content"][0]["type"], "tool_use");
        assert_eq!(message["content"][0]["name"], "now");
        assert_eq!(
            message["content"][0]["input"],
            json!({}),
            "a genuinely argument-less call keeps its empty input"
        );
    }

    // ---- the provider's own web search ----

    /// Every item is announced, finished and repeated by the last event.
    fn answer(items: &[Value], usage: Value) -> Vec<Value> {
        let mut events = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let start = json!({"type": item["type"], "id": item["id"]});
            events.extend([
                json!({"type": "response.output_item.added", "output_index": index, "item": start}),
                json!({"type": "response.output_item.done", "output_index": index, "item": item}),
            ]);
        }
        events.push(json!({"type": "response.completed",
            "response": {"status": "completed", "output": items, "usage": usage}}));
        events
    }

    /// The content that a client puts together from the stream: one block at a
    /// time, each with a start, its deltas and a stop under one index.
    fn streamed_content(events: &[(String, Value)]) -> Vec<Value> {
        let mut content: Vec<Value> = Vec::new();
        let (mut open, mut input) = (None, String::new());
        for (kind, event) in events {
            match kind.as_str() {
                "content_block_start" => {
                    assert_eq!(open.replace(content.len()), None);
                    assert_eq!(event["index"], content.len());
                    let block = &event["content_block"];
                    assert!(block.get("input").is_none_or(|input| *input == json!({})));
                    content.push(block.clone());
                }
                "content_block_delta" => {
                    let open = open.expect("an open block");
                    assert_eq!(event["index"], open);
                    let (block, delta) = (&mut content[open], &event["delta"]);
                    match delta["type"].as_str().unwrap() {
                        "text_delta" => {
                            let text = [&block["text"], &delta["text"]];
                            block["text"] = json!(text.map(|t| t.as_str().unwrap()).concat());
                        }
                        "input_json_delta" => input += delta["partial_json"].as_str().unwrap(),
                        "signature_delta" => block["signature"] = delta["signature"].clone(),
                        other => panic!("{other}"),
                    }
                }
                "content_block_stop" => {
                    let open = open.take().expect("an open block");
                    assert_eq!(event["index"], open);
                    if !input.is_empty() {
                        content[open]["input"] = serde_json::from_str(&input).unwrap();
                        input.clear();
                    }
                }
                _ => {}
            }
        }
        assert_eq!(open, None);
        content
    }

    fn search_item(id: &str, status: &str, action: Value) -> Value {
        json!({"type": "web_search_call", "id": id, "status": status, "action": action})
    }

    /// A search with the address and title of each page, or `None` for one that
    /// did not finish.
    fn search_blocks(id: &str, query: &str, pages: Option<&[[&str; 2]]>) -> [Value; 2] {
        let page = |[url, title]: &[&str; 2]| {
            json!({"type": "web_search_result", "url": url, "title": title,
                   "encrypted_content": "", "page_age": null})
        };
        let content = match pages {
            Some(pages) => pages.iter().map(page).collect(),
            None => json!({"type": "web_search_tool_result_error", "error_code": "unavailable"}),
        };
        [
            json!({"type": "server_tool_use", "id": id, "name": "web_search", "input": {"query": query}}),
            json!({"type": "web_search_tool_result", "tool_use_id": id, "content": content}),
        ]
    }

    #[test]
    fn a_search_that_the_provider_ran_reads_like_one_of_anthropics() {
        let said = |id: &str, text: &str| json!({"type": "message", "id": id, "content": [{"type": "output_text", "text": text}]});
        // OpenAI has several queries and no titles.
        let source = |url: &str| json!({"type": "url", "url": url});
        let sources = [
            source("https://one.example"),
            json!({"type": "api"}),
            source("/posts/b?from=https://b.example"),
            source("https://b.example"),
        ];
        let first = json!({"type": "search", "queries": ["a", "b"], "sources": sources});
        let page = json!({"type": "open_page", "url": "https://one.example"});
        let second = json!({"type": "search", "query": "c",
                            "sources": [{"url": "https://two.example", "title": "Two"}]});
        let items = [
            said("m-1", "I will look."),
            search_item("ws-1", "completed", first),
            search_item("ws-2", "completed", page),
            said("m-2", "One says yes."),
            search_item("ws-3", "completed", second),
            search_item("ws-4", "failed", Value::Null),
            said("m-3", "Two agrees."),
        ];
        let text = |text: &str| json!({"type": "text", "text": text});
        let one = ["https://one.example", "https://b.example"].map(|url| [url, url]);
        let two = [["https://two.example", "Two"]];
        let expected = [
            &[text("I will look.")][..],
            &search_blocks("srvtoolu_llmux_1_ws_1", "a; b", Some(&one)),
            &[text("One says yes.")],
            &search_blocks("srvtoolu_llmux_4_ws_3", "c", Some(&two)),
            &search_blocks("srvtoolu_llmux_5_ws_4", "", None),
            &[text("Two agrees.")],
        ]
        .concat();
        let (mut counted, listed) = (usage_fixture(), usage_fixture());
        counted["num_server_side_tools_used"] = json!(3);
        let grok = || ResponsesSseConverter::new().with_tag("grok");
        for (tag, converter, usage, billed) in [
            ("codex", ResponsesSseConverter::new(), listed, 2),
            ("grok", grok(), counted.clone(), 3),
        ] {
            let mut events = answer(&items, usage);
            // The client has the first version, so the whole answer keeps it too.
            events.last_mut().unwrap()["response"]["output"][1]["action"]["sources"] = json!([]);
            let (converter, events) = run_with(converter, &events);
            let searches = json!({"web_search_requests": billed});
            let end = find(&events, "message_delta");
            assert_eq!(end["usage"]["server_tool_use"], searches);
            assert_eq!(converter.usage().web_search_requests, Some(billed));
            assert_eq!(streamed_content(&events), expected, "{tag}");
            let message = converter.into_message_json().unwrap();
            assert_eq!(message["content"], json!(expected), "{tag}");
            assert_eq!(message["usage"]["server_tool_use"], searches);
        }
        let (converter, events) = run(&answer(&items[..1], usage_fixture()));
        assert_eq!(converter.usage().web_search_requests, None);
        assert!(find(&events, "message_delta")["usage"]["server_tool_use"].is_null());
        // xAI also bills a page that the model opens without a search.
        let (converter, events) = run_with(grok(), &answer(&items[2..3], counted));
        assert_eq!(converter.usage().web_search_requests, Some(3));
        assert_eq!(streamed_content(&events), [Value::Null; 0]);
    }

    /// Claude Code shows the searches of a running answer. What began before a
    /// search still goes first: Grok can begin an item before it ends another.
    #[test]
    fn a_search_is_shown_when_all_before_it_has_ended() {
        let said = |id: &str| json!({"type": "message", "id": id, "content": [{"type": "output_text", "text": id}]});
        let call = json!({"type": "function_call", "id": "fc", "call_id": "c", "name": "f", "arguments": "{}", "status": "completed"});
        let action = json!({"type": "search", "query": "a", "sources": []});
        let search = search_item("ws", "completed", action);
        let text = |text: &str| json!({"type": "text", "text": text});
        let tool = json!({"type": "tool_use", "id": "c", "name": "f", "input": {}});
        // Each step with the number of blocks that begin at it.
        for (items, steps, others) in [
            (
                vec![search.clone(), said("last")],
                "added 0: 0, done 0: 2, added 1: 1, done 1: 0, end: 0",
                vec![text("last")],
            ),
            // The text is still open.
            (
                vec![said("one"), search.clone(), said("last")],
                "added 0: 1, delta 0: 0, added 1: 0, done 1: 0, done 0: 2, added 2: 1, done 2: 0, end: 0",
                vec![text("one"), text("last")],
            ),
            // The next text begins before the one in front of the search has ended.
            (
                vec![said("one"), search.clone(), said("last")],
                "added 0: 1, delta 0: 0, added 1: 0, done 1: 0, added 2: 0, done 0: 3, done 2: 0, end: 0",
                vec![text("one"), text("last")],
            ),
            // The search is still running, and the text waits for its end.
            (
                vec![search.clone(), said("last")],
                "added 0: 0, added 1: 0, delta 1: 0, done 0: 3, done 1: 0, end: 0",
                vec![text("last")],
            ),
            // The call is still open, and the text waits for its end.
            (
                vec![call, said("one"), search.clone(), said("last")],
                "added 0: 1, added 1: 0, delta 1: 0, added 2: 0, done 2: 0, done 0: 1, done 1: 2, added 3: 1, done 3: 0, end: 0",
                vec![tool, text("one"), text("last")],
            ),
            // Only the last event ends the text.
            (
                vec![said("one"), search],
                "added 0: 1, delta 0: 0, added 1: 0, done 1: 0, end: 2",
                vec![text("one")],
            ),
        ] {
            let mut converter = ResponsesSseConverter::new();
            let mut sent = Vec::new();
            for step in steps.split(", ") {
                let (step, begun) = step.split_once(": ").unwrap();
                let (kind, at) = step.split_once(' ').unwrap_or((step, "0"));
                let at = at.parse::<usize>().unwrap();
                let mut item = items[at].clone();
                let value = match kind {
                    "end" => json!({"type": "response.completed",
                        "response": {"status": "completed", "usage": usage_fixture()}}),
                    "delta" => json!({"type": "response.output_text.delta", "item_id": item["id"],
                        "output_index": at, "content_index": 0, "delta": item["content"][0]["text"]}),
                    _ => {
                        if kind == "added" {
                            let item = item.as_object_mut().unwrap();
                            item.retain(|key, _| ["type", "id", "call_id", "name"].contains(&&**key));
                        }
                        json!({"type": format!("response.output_item.{kind}"), "output_index": at, "item": item})
                    }
                };
                let events = parse_events(converter.on_event(&event(&value)));
                let starts = events.iter().filter(|(k, _)| k == "content_block_start");
                assert_eq!(starts.count().to_string(), begun, "{step} of {steps}");
                sent.extend(events);
            }
            let at = items.iter().position(|item| item["id"] == "ws").unwrap();
            let id = format!("srvtoolu_llmux_{at}_ws");
            let found = search_blocks(&id, "a", Some(&[]));
            let expected = [&others[..at], &found, &others[at..]].concat();
            assert_eq!(streamed_content(&sent), expected, "{steps}");
            let message = converter.into_message_json().unwrap();
            assert_eq!(message["content"], json!(expected), "{steps}");
        }
    }

    /// xAI gives all reasoning of an answer one id, before and after a search.
    #[test]
    fn an_id_at_another_place_is_another_item() {
        let thought = |cipher: &str| json!({"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": cipher});
        let said = |text: &str| json!({"type": "message", "id": "msg", "content": [{"type": "output_text", "text": text}]});
        let action = json!({"type": "search", "query": "a", "sources": []});
        let items = [
            thought("before"),
            said("I will look."),
            search_item("ws", "completed", action),
            thought("after"),
            said("Found it."),
        ];
        let mut events = answer(&items, usage_fixture());
        let first = |event: &Value| event["output_index"] == 4;
        let at = events.iter().position(first).unwrap() + 1;
        events.insert(at, json!({"type": "response.output_text.delta", "item_id": "msg", "output_index": 4, "content_index": 0, "delta": "Found"}));
        // The end of an item may leave its type out.
        let end = &mut events[at - 2]["item"];
        assert_eq!(
            end.as_object_mut().unwrap().remove("type"),
            Some(json!("reasoning"))
        );
        let grok = ResponsesSseConverter::new().with_tag("grok");
        let (converter, events) = run_with(
            grok.with_reasoning_replay(Some(ResponsesFlavor::Grok)),
            &events,
        );
        let thinking = |cipher: &str| {
            let signature =
                super::super::responses_request::reasoning_signature(ResponsesFlavor::Grok, cipher);
            messages_out::thinking("", Some(&signature))
        };
        let text = |text: &str| json!({"type": "text", "text": text});
        let expected = [
            &[thinking("before"), text("I will look.")][..],
            &search_blocks("srvtoolu_llmux_2_ws", "a", Some(&[])),
            &[thinking("after"), text("Found it.")],
        ]
        .concat();
        assert_eq!(streamed_content(&events), expected);
        assert!(events
            .iter()
            .any(|(_, event)| event["delta"]["text"] == "Found"));
        let message = converter.into_message_json().unwrap();
        assert_eq!(message["content"], json!(expected));
        // The last event lists them by place, in whatever order they came.
        let mut events = answer(&[said("a"), said("b")], usage_fixture());
        events[..4].rotate_left(2);
        let (converter, _) = run(&events);
        let message = converter.into_message_json().unwrap();
        assert_eq!(message["content"], json!([text("b"), text("a")]));
    }

    /// An answer can end before its searches do. A text waits for them.
    #[test]
    fn the_last_event_can_end_a_search() {
        let action = |query: &str| json!({"type": "search", "query": query});
        let mut whole = search_item("ws-1", "completed", action("a"));
        whole["action"]["sources"] = json!([{"url": "https://one.example", "title": "One"}]);
        let cut = search_item("ws-2", "searching", action("b"));
        let begun = search_item("ws-3", "in_progress", Value::Null);
        let one = [["https://one.example", "One"]];
        let said = json!({"type": "message", "id": "m-1", "content": [{"type": "output_text", "text": "So."}]});
        let mut events = answer(&[whole, cut, begun, said], Value::Null);
        events.retain(|event| {
            event["type"] != "response.output_item.done" || event["item"]["type"] == "message"
        });
        let mut end = incomplete_event(Some("max_output_tokens"));
        // The searches of an answer count without its tokens too.
        end["response"]["usage"] = Value::Null;
        let last = events.last_mut().unwrap();
        end["response"]["output"] = last["response"]["output"].take();
        *last = end;
        let (converter, events) = run(&events);
        let expected = [
            &search_blocks("srvtoolu_llmux_0_ws_1", "a", Some(&one))[..],
            &search_blocks("srvtoolu_llmux_1_ws_2", "b", None),
            &search_blocks("srvtoolu_llmux_2_ws_3", "", None),
            &[json!({"type": "text", "text": "So."})],
        ]
        .concat();
        assert_eq!(streamed_content(&events), expected);
        assert_eq!(converter.usage().web_search_requests, Some(1));
        let message = converter.into_message_json().unwrap();
        assert_eq!(message["content"], json!(expected));
        assert_eq!(message["stop_reason"], "max_tokens");
    }

    // ---- T3: output identity (interleaved / out-of-order items) ----

    /// Everything a client accumulates for the tool block at `index` before
    /// parsing its arguments.
    fn partial_json(events: &[(String, Value)], index: u64) -> String {
        events
            .iter()
            .filter(|(t, v)| {
                t == "content_block_delta"
                    && v["index"] == index
                    && v["delta"]["type"] == "input_json_delta"
            })
            .filter_map(|(_, v)| v["delta"]["partial_json"].as_str())
            .collect()
    }

    /// Every streamed text payload, concatenated in emission order — what the
    /// client renders across however many text blocks the wire used.
    fn streamed_text(events: &[(String, Value)]) -> String {
        events
            .iter()
            .filter(|(t, v)| t == "content_block_delta" && v["delta"]["type"] == "text_delta")
            .filter_map(|(_, v)| v["delta"]["text"].as_str())
            .collect()
    }

    /// A message item and a function_call item whose deltas INTERLEAVE, and
    /// whose `output_item.done` events arrive tool-first (non-sequential).
    /// Shapes match the documented Responses wire: deltas carry `item_id` +
    /// `output_index`, lifecycle events carry `output_index` + `item.id`.
    fn interleaved_stream() -> Vec<Value> {
        vec![
            json!({"type": "response.created",
                   "response": {"id": "resp_mix", "model": "gpt-5.5"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "status": "in_progress",
                            "role": "assistant", "content": []}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "content_index": 0, "delta": "I will "}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                            "name": "Bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 1, "delta": "{\"command\":\"ls"}),
            // Text for item 0 arriving while item 1 is the live tool call.
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "content_index": 0, "delta": "check <tag> it."}),
            // The bytes the single-open-block converter silently discards.
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 1, "delta": "\"}"}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                            "name": "Bash", "arguments": "{\"command\":\"ls\"}"}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "status": "completed",
                            "role": "assistant",
                            "content": [{"type": "output_text",
                                         "text": "I will check <tag> it."}]}}),
            json!({"type": "response.completed",
                   "response": {"id": "resp_mix", "status": "completed",
                                "incomplete_details": null, "usage": usage_fixture()}}),
        ]
    }

    #[test]
    fn interleaved_text_and_tool_items_keep_every_argument_byte() {
        let (converter, events) = run(&interleaved_stream());
        let message = converter.into_message_json().expect("aggregate");
        let tool = message["content"]
            .as_array()
            .expect("content")
            .iter()
            .find(|b| b["type"] == "tool_use")
            .expect("the tool call survives interleaving");
        assert_eq!(tool["name"], "Bash");
        assert_eq!(tool["id"], "call_1");
        assert_eq!(
            tool["input"]["command"], "ls",
            "argument deltas that arrive while another item is live must be \
             routed by item identity, not dropped"
        );
        // The same bytes must reach the streaming client, on ONE tool block.
        let tool_indexes: Vec<u64> = events
            .iter()
            .filter(|(t, v)| t == "content_block_start" && v["content_block"]["type"] == "tool_use")
            .filter_map(|(_, v)| v["index"].as_u64())
            .collect();
        assert_eq!(
            tool_indexes.len(),
            1,
            "one upstream call is one Anthropic block, never two half-written ones"
        );
        assert_eq!(
            partial_json(&events, tool_indexes[0]),
            "{\"command\":\"ls\"}"
        );
    }

    /// ONE message item carrying TWO content parts whose deltas interleave
    /// (A1 B1 A2 B2). Parts are the second axis of output identity: without
    /// `content_index` in the key every delta lands in one block and the
    /// client renders the scrambled `A1B1A2B2`.
    fn multipart_message_stream() -> Vec<Value> {
        vec![
            json!({"type": "response.created", "response": {"id": "resp_parts"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "status": "in_progress",
                            "role": "assistant", "content": []}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "content_index": 0, "delta": "A1"}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "content_index": 1, "delta": "B1"}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "content_index": 0, "delta": "A2"}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "content_index": 1, "delta": "B2"}),
            json!({"type": "response.content_part.done", "item_id": "msg_1",
                   "output_index": 0, "content_index": 0,
                   "part": {"type": "output_text", "annotations": [], "text": "A1A2"}}),
            json!({"type": "response.content_part.done", "item_id": "msg_1",
                   "output_index": 0, "content_index": 1,
                   "part": {"type": "output_text", "annotations": [], "text": "B1B2"}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "status": "completed",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "A1A2"},
                                        {"type": "output_text", "text": "B1B2"}]}}),
            json!({"type": "response.completed",
                   "response": {"id": "resp_parts", "status": "completed",
                                "incomplete_details": null, "usage": usage_fixture()}}),
        ]
    }

    #[test]
    fn interleaved_content_parts_stay_distinct_and_ordered() {
        let (converter, events) = run(&multipart_message_stream());
        let message = converter.into_message_json().expect("aggregate");
        let content = message["content"].as_array().expect("content");
        assert_eq!(
            content.len(),
            2,
            "two content parts of one item are two blocks, not one: {content:?}"
        );
        assert_eq!(
            content[0]["text"], "A1A2",
            "part 0 keeps only its own deltas, in order"
        );
        assert_eq!(content[1]["text"], "B1B2", "part 1 likewise");
        assert_eq!(
            events
                .iter()
                .filter(|(t, _)| t == "content_block_start")
                .count(),
            2,
            "no duplicate empty block from the item-level announcement: {events:?}"
        );
    }

    #[test]
    fn content_part_done_releases_the_wire_for_the_next_part() {
        // Part-level `done` must finish that part so a buffered sibling can
        // start streaming, rather than everything draining at the terminal.
        let (_, events) = run(&multipart_message_stream());
        let terminal = events
            .iter()
            .position(|(t, _)| t == "message_delta")
            .expect("message_delta");
        let closes = events
            .iter()
            .take(terminal)
            .filter(|(t, _)| t == "content_block_stop")
            .count();
        assert_eq!(
            closes, 2,
            "both parts close on their own `content_part.done`, before the tail"
        );
    }

    /// `(id, name)` of every `tool_use` block ANNOUNCED on the wire, in order.
    fn streamed_tool_calls(events: &[(String, Value)]) -> Vec<(String, String)> {
        events
            .iter()
            .filter(|(t, v)| t == "content_block_start" && v["content_block"]["type"] == "tool_use")
            .map(|(_, v)| {
                (
                    v["content_block"]["id"].as_str().unwrap_or("").to_string(),
                    v["content_block"]["name"]
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect()
    }

    /// `(id, input)` of every `tool_use` block in the non-stream aggregate.
    fn aggregate_tool_calls(message: &Value) -> Vec<(String, Value)> {
        message["content"]
            .as_array()
            .expect("content")
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| {
                (
                    b["id"].as_str().unwrap_or("").to_string(),
                    b["input"].clone(),
                )
            })
            .collect()
    }

    #[test]
    fn completion_phase_replay_is_opt_in_and_only_on_known_text() {
        let mut frames = text_only_turn();
        frames[1]["item"]["phase"] = json!("commentary");
        frames.splice(
            4..4,
            [
                json!({"type":"response.output_item.done","item":{"id":"m","type":"message",
                "phase":"final_answer","content":[{"type":"output_text","text":"ok"}]}}),
                json!({"type":"response.output_item.done","item":{"id":"m2","type":"message",
                "phase":"future","content":[{"type":"output_text","text":"!"}]}}),
                json!({"type":"response.output_item.done","item":{"id":"f","type":"function_call",
                "phase":"partial_answer","call_id":"c","name":"now","arguments":"{}"}}),
            ],
        );
        for flavor in [
            Some(ResponsesFlavor::Grok),
            Some(ResponsesFlavor::Codex),
            None,
        ] {
            let (converter, events) = run_with(
                ResponsesSseConverter::new().with_phase_replay(flavor),
                &frames,
            );
            let message = converter.into_message_json().unwrap();
            let starts: Vec<_> = events
                .iter()
                .filter(|(t, _)| t == "content_block_start")
                .collect();
            for (i, phase) in ["commentary", "final_answer", "", ""].iter().enumerate() {
                let expected = flavor
                    .filter(|_| !phase.is_empty())
                    .map(|f| json!(format!("{}:{phase}", f.label())));
                assert_eq!(
                    starts[i].1["content_block"].get("llmux_phase"),
                    expected.as_ref()
                );
                assert_eq!(message["content"][i].get("llmux_phase"), expected.as_ref());
            }
        }
    }

    #[test]
    fn completion_only_parallel_reads_keep_their_inputs() {
        let read = |n| {
            json!({"type":"function_call", "id":format!("f{n}"),
                              "call_id":format!("c{n}"), "name":"Read"})
        };
        let frames = [
            json!({"type":"response.output_item.added","output_index":0,"item":read(1)}),
            json!({"type":"response.output_item.added","output_index":1,"item":read(2)}),
            json!({"type":"response.function_call_arguments.done","item_id":"f2",
                   "arguments":r#"{"file_path":"b"}"#}),
            json!({"type":"response.output_item.done","output_index":1,"item":read(2)}),
            json!({"type":"response.function_call_arguments.done","output_index":0,
                   "arguments":r#"{"file_path":"a"}"#}),
            json!({"type":"response.output_item.done","output_index":0,"item":read(1)}),
            json!({"type":"response.completed","response":{"output":[read(1),read(2)]}}),
        ];
        for hold in [false, true] {
            let (converter, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(hold, None),
                &frames,
            );
            assert_closed_blocks(&events);
            assert_eq!(
                streamed_tool_calls(&events),
                [("c1".into(), "Read".into()), ("c2".into(), "Read".into())]
            );
            let message = converter.into_message_json().unwrap();
            for (i, path) in ["a", "b"].iter().enumerate() {
                let input = json!({"file_path":path});
                assert_eq!(partial_json(&events, i as u64), input.to_string());
                assert_eq!(message["content"][i]["input"], input);
                assert_eq!(message["content"][i]["id"], format!("c{}", i + 1));
            }
        }
    }

    #[test]
    fn completion_snapshots_finish_prefixes_once() {
        let mut frames = completed_with_tool_args(r#"{"x":"水"}"#);
        frames[2]["delta"] = json!(r#"{"x":""#);
        for repeat in [false, true] {
            if repeat {
                frames.insert(
                    3,
                    json!({"type":"response.function_call_arguments.done",
                    "item_id":"fc_1","arguments":frames[3]["item"]["arguments"]}),
                );
            }
            let (converter, events) = run(&frames);
            assert_eq!(partial_json(&events, 0), r#"{"x":"水"}"#);
            assert_eq!(
                converter.into_message_json().unwrap()["content"][0]["input"]["x"],
                "水"
            );
        }
        let (converter, events) = run(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"안"}),
            json!({"type":"response.output_text.done","item_id":"m","text":"안녕"}),
            json!({"type":"response.output_text.done","item_id":"m","content_index":1,"text":"!"}),
            json!({"type":"response.content_part.done","item_id":"m","content_index":2,
                   "part":{"type":"output_text","text":"?"}}),
            json!({"type":"response.completed"}),
        ]);
        assert_eq!(streamed_text(&events), "안녕!?");
        assert_eq!(
            converter.into_message_json().unwrap()["content"][1]["text"],
            "!"
        );
    }

    #[test]
    fn completion_final_items_work_with_or_without_announcements() {
        let text =
            json!({"type":"message","id":"m","content":[{"type":"output_text","text":"Hi"}]});
        let tool = json!({"type":"function_call","id":"f","call_id":"c","name":"Read",
                          "arguments":r#"{"file_path":"a"}"#});
        let frames = [
            json!({"type":"response.output_item.done","item":text}),
            json!({"type":"response.output_item.done","item":tool}),
            json!({"type":"response.completed","response":{"output":[text,tool]}}),
        ];
        for start in [0, 2] {
            let (converter, events) = run(&frames[start..]);
            assert_eq!(streamed_text(&events), "Hi");
            assert_eq!(streamed_tool_calls(&events), [("c".into(), "Read".into())]);
            assert_eq!(partial_json(&events, 1), tool["arguments"]);
            let message = converter.into_message_json().unwrap();
            assert_eq!(message["stop_reason"], "tool_use");
            assert_eq!(message["content"][1]["input"]["file_path"], "a");
        }
    }

    #[test]
    fn failed_terminal_cannot_release_a_tool_even_with_a_cap_reason() {
        for kind in ["response.completed", "response.incomplete"] {
            for failure in [
                json!({"status":"failed"}),
                json!({"error":{"message":"not complete"}}),
            ] {
                let mut event = incomplete_event(Some("max_output_tokens"));
                event["type"] = json!(kind);
                let response = &mut event["response"];
                response
                    .as_object_mut()
                    .unwrap()
                    .extend(failure.as_object().unwrap().clone());
                response["output"] = json!([{"type":"function_call","id":"f","call_id":"bad",
                    "name":"Read","arguments":"{}","status":"completed"}]);
                let (converter, events) = run(&[event]);
                assert!(
                    !events
                        .iter()
                        .any(|(_, e)| e["content_block"]["type"] == "tool_use"),
                    "{events:?}"
                );
                assert!(!types(&events).contains(&"message_stop"));
                assert!(types(&events).contains(&"error"));
                assert_eq!(converter.raw_usage(), Some(&usage_fixture()));
                assert!(converter.into_message_json().is_none());
            }
        }
    }

    #[test]
    fn buffered_completed_call_requires_a_consistent_final_status() {
        let f = two_tool_calls();
        // c1 is unresolved; c2 arrives only at completion and cannot start yet.
        let mut done = f[6].clone();
        done["item"]["status"] = json!("completed");
        let mut first = f[3]["item"].clone();
        first["status"] = json!("completed");
        for status in [
            json!("in_progress"),
            json!("failed"),
            json!("incomplete"),
            Value::Null,
            json!("nonsense"),
            json!(false),
        ] {
            for mut retry in [done["item"].clone(), json!({"call_id":"c2"})] {
                retry["status"] = status.clone();
                let reject = |end| {
                    assert_rejected_before_delivery(&[f[1].clone(), done.clone(), end]);
                };
                let mut cap = incomplete_event(Some("max_output_tokens"));
                cap["response"]["output"] = json!([retry]);
                reject(cap.clone());
                cap["type"] = json!("response.completed");
                reject(cap);
                // Even confirming c1 first must not leak staged calls from a bad batch.
                for batch in [json!([first, retry]), json!([retry, first])] {
                    for end in terminal_batches(batch) {
                        reject(end);
                    }
                }
                assert_rejected_before_delivery(&[
                    f[1].clone(),
                    done.clone(),
                    json!({"type":"response.output_item.done","item":retry}),
                    json!({"type":"response.completed","response":{"output":[first]}}),
                ]);
            }
        }
    }

    #[test]
    fn buffered_completed_call_cannot_be_reannounced_as_in_progress() {
        let mut f = two_tool_calls();
        f[6]["item"]["status"] = json!("completed");
        let mut retry = f[4].clone();
        retry["item"]["status"] = json!("in_progress");
        assert_rejected_before_delivery(&[
            f[1].clone(),
            f[4].clone(),
            f[6].clone(),
            retry,
            incomplete_event(Some("max_output_tokens")),
        ]);
    }

    #[test]
    fn buffered_completed_call_rejects_a_changed_snapshot_even_without_status() {
        let mut f = two_tool_calls();
        f[6]["item"]["status"] = json!("completed");
        for end in terminal_batches(json!([{"id":"fc_2","arguments":"{}"}])) {
            assert_rejected_before_delivery(&[f[1].clone(), f[6].clone(), end]);
        }
    }

    #[test]
    fn buffered_completed_call_survives_omission_but_not_conflicting_ids() {
        let f = two_tool_calls();
        let mut done = f[6].clone();
        done["item"]["status"] = json!("completed");
        for item in [json!({"id":"fc_2"}), done["item"].clone()] {
            let mut cap = incomplete_event(Some("max_output_tokens"));
            cap["response"]["output"] = json!([item]);
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(true, None),
                &[f[1].clone(), done.clone(), cap.clone()],
            );
            assert_eq!(streamed_tool_calls(&events), [("c2".into(), "Read".into())]);
            assert_eq!(partial_json(&events, 0), f[5]["delta"]);
            let message = c.into_message_json().unwrap();
            assert_eq!(message["stop_reason"], "max_tokens");
            assert_eq!(
                aggregate_tool_calls(&message),
                [("c2".into(), json!({"path":"/a"}))]
            );

            cap["response"]["output"][0]["call_id"] = json!("c1");
            assert_rejected_before_delivery(&[f[1].clone(), done.clone(), cap]);
        }
    }

    #[test]
    fn completion_capped_snapshots_preserve_text_and_only_completed_calls() {
        let text = json!({"type":"message","id":"m","status":"incomplete",
            "content":[{"type":"output_text","text":"partial answer"}]});
        let read = json!({"type":"function_call","id":"f","call_id":"ok","name":"Read",
            "status":"completed","arguments":r#"{"file_path":"a"}"#});
        let cut = json!({"type":"function_call","id":"u","call_id":"cut","name":"Read",
            "status":"incomplete","arguments":"{}"});
        for kind in ["response.incomplete", "response.completed"] {
            let mut terminal = incomplete_event(Some("max_output_tokens"));
            terminal["type"] = json!(kind);
            terminal["response"]["output"] = json!([text, read, cut]);
            let (converter, events) = run(&[
                json!({"type":"response.output_text.delta","item_id":"m","delta":"part"}),
                terminal,
            ]);
            assert_eq!(streamed_text(&events), "partial answer");
            assert_eq!(partial_json(&events, 1), read["arguments"]);
            assert_eq!(streamed_tool_calls(&events), [("ok".into(), "Read".into())]);
            let message = converter.into_message_json().unwrap();
            assert_eq!(message["stop_reason"], "max_tokens");
            assert_eq!(message["content"][0]["text"], "partial answer");
            assert_eq!(message["content"][1]["id"], "ok");
            assert_eq!(message["content"].as_array().unwrap().len(), 2);
        }
    }

    #[test]
    fn completion_cap_cannot_approve_an_unfinished_object() {
        let frames = completed_with_tool_args(r#"{"x":1}"#);
        let (converter, events) = run(&[
            frames[1].clone(),
            frames[2].clone(),
            incomplete_event(Some("max_output_tokens")),
        ]);
        assert!(serde_json::from_str::<Value>(&partial_json(&events, 0)).is_err());
        assert!(aggregate_tool_calls(&converter.into_message_json().unwrap()).is_empty());
    }

    #[test]
    fn completion_empty_placeholders_are_not_finished_calls() {
        let frames = completed_with_tool_args("");
        let mut item = frames[3].clone();
        item["item"].as_object_mut().unwrap().remove("arguments");
        for terminal in [frames[4].clone(), json!({"type":"response.failed"})] {
            let (converter, events) = run(&[frames[1].clone(), item.clone(), terminal]);
            assert_eq!(types(&events).last(), Some(&"error"));
            assert!(!types(&events).contains(&"content_block_stop"));
            assert!(converter.into_message_json().is_none());
        }
        item["item"]["status"] = json!("incomplete");
        item["item"]["arguments"] = json!("");
        let (converter, events) = run(&[
            frames[1].clone(),
            item,
            incomplete_event(Some("max_output_tokens")),
        ]);
        assert_eq!(partial_json(&events, 0), TRUNCATION_MARKER);
        assert!(aggregate_tool_calls(&converter.into_message_json().unwrap()).is_empty());
    }

    #[test]
    fn completion_legacy_final_output_does_not_duplicate_the_live_block() {
        let (converter, events) = run(&[
            json!({"type":"response.output_text.delta","delta":"he"}),
            json!({"type":"response.completed","response":{"output":[{"type":"message",
                   "content":[{"type":"output_text","text":"hello"}]}]}}),
        ]);
        assert_eq!(streamed_text(&events), "hello");
        assert_eq!(
            converter.into_message_json().unwrap()["content"][0]["text"],
            "hello"
        );
    }

    #[test]
    fn anonymous_snapshots_skip_ignored_or_omitted_items_without_repeating_text() {
        for kind in ["web_search_call", "reasoning"] {
            for present in [false, true] {
                for mut end in [
                    json!({"type":"response.completed","response":{}}),
                    incomplete_event(Some("max_output_tokens")),
                ] {
                    let preceding = json!({"type":kind});
                    let mut output = Vec::new();
                    if present {
                        output.push(preceding.clone());
                    }
                    output.push(json!({"type":"message","id":"m","content":[{"type":"output_text","text":"hello"}]}));
                    end["response"]["output"] = json!(output);
                    let (c, events) = run(&[
                        json!({"type":"response.output_item.added","item":preceding}),
                        json!({"type":"response.output_item.done","item":preceding}),
                        json!({"type":"response.output_text.delta","delta":"hel"}),
                        end,
                    ]);
                    assert_eq!(c.error_message(), None);
                    assert_eq!(streamed_text(&events), "hello");
                    assert_eq!(
                        c.into_message_json().unwrap()["content"],
                        json!([{"type":"text","text":"hello"}])
                    );
                }
            }
        }
    }

    #[test]
    fn anonymous_text_ignores_a_null_call_id_but_tool_ids_still_require_strings() {
        let (c, events) = run(&[
            json!({"type":"response.output_item.added","item":{"type":"message","call_id":null}}),
            json!({"type":"response.output_text.delta","delta":"hel","call_id":null}),
            json!({"type":"response.output_item.done","item":{"type":"web_search_call"}}),
            json!({"type":"response.completed","response":{"output":[{"type":"message","call_id":null,
                       "content":[{"type":"output_text","text":"hello"}]}]}}),
        ]);
        assert_eq!(c.error_message(), None);
        assert_eq!(streamed_text(&events), "hello");
        assert_eq!(
            c.into_message_json().unwrap()["content"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let f = two_tool_calls();
        let (c, events) = run_with(
            ResponsesSseConverter::new().with_client_delivery(true, None),
            &[
                f[1].clone(),
                json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":null,"arguments":"{}","status":"completed"}}),
                f[7].clone(),
            ],
        );
        assert_eq!(types(&events).last(), Some(&"error"));
        assert!(streamed_tool_calls(&events).is_empty());
        assert!(c.into_message_json().is_none());
    }

    #[test]
    fn terminal_anonymous_items_do_not_count_emitted_blocks() {
        let reasoning = json!({"type":"reasoning","summary":[]});
        let call = json!({"type":"function_call","call_id":"c","name":"Read"});
        let args = r#"{"file_path":"a"}"#;
        let mut read = call.clone();
        read["arguments"] = json!(args);
        let (c, events) = run(&[
            json!({"type":"response.output_item.added","item":reasoning}),
            json!({"type":"response.output_item.done","item":reasoning}),
            json!({"type":"response.output_item.added","item":call}),
            json!({"type":"response.function_call_arguments.delta","delta":args}),
            json!({"type":"response.output_item.done","item":read}),
            json!({"type":"response.completed","response":{"output":[reasoning,read]}}),
        ]);
        assert_eq!(c.error_message(), None);
        assert_eq!(streamed_tool_calls(&events), [("c".into(), "Read".into())]);
        assert_eq!(partial_json(&events, 0), args);
        assert_eq!(
            aggregate_tool_calls(&c.into_message_json().unwrap()),
            [("c".into(), json!({"file_path":"a"}))]
        );

        let (c, events) = run(&[
            json!({"type":"response.output_text.delta","delta":"hel"}),
            json!({"type":"response.completed","response":{"output":[reasoning,
                {"type":"message","content":[{"type":"output_text","text":"hello"}]}]}}),
        ]);
        assert_eq!(streamed_text(&events), "hello");
        assert_eq!(
            c.into_message_json().unwrap()["content"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn terminal_cap_overrules_a_statusless_item_before_its_block_can_close() {
        let frames = completed_with_tool_args(r#"{"x":1}"#);
        let mut item = frames[3]["item"].clone();
        item.as_object_mut().unwrap().remove("arguments");
        let mut c = ResponsesSseConverter::new();
        for frame in [
            frames[1].clone(),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"x\":"}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":frames[2]["delta"]}),
            json!({"type":"response.output_item.done","item":item}),
        ] {
            let batch = String::from_utf8(c.on_event(&event(&frame))).unwrap();
            assert!(!batch.contains("content_block_stop"), "{batch}");
        }
        let mut terminal = incomplete_event(Some("max_output_tokens"));
        item["status"] = json!("incomplete");
        terminal["response"]["output"] = json!([item]);
        let (c, events) = run_with(c, &[terminal]);
        assert_eq!(partial_json(&events, 0), TRUNCATION_MARKER);
        assert_eq!(
            types(&events)
                .iter()
                .filter(|&&t| t == "content_block_stop")
                .count(),
            1
        );
        let message = c.into_message_json().unwrap();
        assert_eq!(message["stop_reason"], "max_tokens");
        assert!(aggregate_tool_calls(&message).is_empty());
    }

    #[test]
    fn review_phase_on_item_or_terminal_snapshot_reaches_streamed_text() {
        for late in [false, true] {
            let mut frames = text_only_turn();
            let mut item = frames[3]["item"].clone();
            item["phase"] = json!("commentary");
            if late {
                frames[4]["response"]["output"] = json!([item]);
            } else {
                frames[3]["item"] = item;
            }
            frames.insert(
                3,
                json!({"type":"response.content_part.done","item_id":"msg_1",
                "content_index":0,"part":{"type":"output_text","text":"hello"}}),
            );
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_phase_replay(Some(ResponsesFlavor::Codex)),
                &frames,
            );
            assert_eq!(streamed_text(&events), "hello");
            assert_eq!(
                find(&events, "content_block_start")["content_block"]["llmux_phase"],
                "codex:commentary"
            );
            assert_eq!(
                c.into_message_json().unwrap()["content"][0]["llmux_phase"],
                "codex:commentary"
            );
        }
    }

    #[test]
    fn segments_unscoped_client_streams_text_and_confirmed_tool_before_terminal() {
        for flavor in [ResponsesFlavor::Codex, ResponsesFlavor::Grok] {
            for known in [false, true] {
                let mut c = ResponsesSseConverter::new()
                    .with_client_delivery(true, None)
                    .with_phase_replay(Some(flavor));
                let mut frames = text_only_turn();
                if known {
                    frames[1]["item"]["phase"] = json!("commentary");
                }
                let mut early = Vec::new();
                for frame in &frames[..3] {
                    early.extend(c.on_event(&event(frame)));
                }
                let early = String::from_utf8(early).unwrap();
                assert!(
                    early.contains("text_delta") && early.contains("hello"),
                    "{early}"
                );
                assert_eq!(early.contains("llmux_phase"), known);
                assert!(!early.contains("ref:"));
                frames[3]["item"]["phase"] = json!("commentary");
                c.on_event(&event(&frames[3]));
                let call = json!({"type":"response.output_item.done","item":{"type":"function_call",
                    "call_id":"c","name":"Read","arguments":"{}","status":"completed"}});
                let tool = String::from_utf8(c.on_event(&event(&call))).unwrap();
                assert!(tool.contains("tool_use") && tool.contains("content_block_stop"));
                let (c, rest) = run_with(c, &frames[4..]);
                assert!(!types(&rest).contains(&"content_block_start"));
                assert_eq!(
                    c.into_message_json().unwrap()["content"][0]["llmux_phase"],
                    format!("{}:commentary", flavor.label())
                );
            }
        }
    }

    #[test]
    fn segments_repeated_text_announcement_validates_each_original_prefix() {
        let added = json!({"type":"response.output_item.added","item":{"type":"message","id":"m",
            "content":[{"type":"output_text","text":"한"},{"type":"output_text","text":"two"}]}});
        let more = json!({"type":"response.output_text.delta","item_id":"m","delta":"글"});
        let end = json!({"type":"response.completed"});
        let snapshot = json!({"type":"response.output_item.done","item":{"type":"message","id":"m",
            "content":[{"type":"output_text","text":"한글"},{"type":"output_text","text":"two"}]}});
        for with_snapshot in [false, true] {
            let mut frames = vec![added.clone(), added.clone(), more.clone(), added.clone()];
            if with_snapshot {
                frames.push(snapshot.clone());
            }
            frames.push(end.clone());
            let (c, events) = run(&frames);
            assert_eq!(c.error_message(), None);
            assert_eq!(streamed_text(&events), "한글two");
            assert_eq!(
                c.into_message_json().unwrap()["content"],
                json!([{"type":"text","text":"한글"},{"type":"text","text":"two"}])
            );
        }
        for (part, replacement) in [(0, "한글"), (1, "different")] {
            let mut changed = added.clone();
            changed["item"]["content"][part]["text"] = json!(replacement);
            let (c, events) = run(&[added.clone(), more.clone(), changed, end.clone()]);
            assert_eq!(types(&events).last(), Some(&"error"));
            assert!(c.into_message_json().is_none());
        }
    }

    #[test]
    fn segments_split_text_replays_only_validated_wire_fragments_on_the_next_request() {
        let cache = std::sync::Arc::new(LatePhases::default());
        let scope = |tenant: &str, session: &str| {
            PhaseSession::new(cache.clone(), (tenant.into(), session.into()))
        };
        let plan = RequestPlan {
            upstream_model: "test-model",
            effort: None,
            priority_tier: false,
        };
        for (flavor, other) in [
            (ResponsesFlavor::Codex, ResponsesFlavor::Grok),
            (ResponsesFlavor::Grok, ResponsesFlavor::Codex),
        ] {
            for phase_at_resume in [false, true] {
                let mut frames = vec![
                    json!({"type":"response.output_item.added","item":{"type":"message","id":"a"}}),
                    json!({"type":"response.output_text.delta","item_id":"a","delta":"한"}),
                    json!({"type":"response.output_item.added","item":{"type":"message","id":"b"}}),
                    json!({"type":"response.output_text.delta","item_id":"b","delta":"middle"}),
                    json!({"type":"response.output_item.done","item":{"type":"message","id":"b","phase":"partial_answer"}}),
                ];
                if !phase_at_resume {
                    frames.push(
                        json!({"type":"response.output_text.delta","item_id":"a","delta":"글"}),
                    );
                }
                frames.push(
                    json!({"type":"response.output_item.done","item":{"type":"message","id":"a",
                    "content":[{"type":"output_text","text":"한글!"}],"phase":"commentary"}}),
                );
                for valid in [true, false] {
                    let mut turn = frames.clone();
                    turn.push(if valid {
                        json!({"type":"response.completed"})
                    } else {
                        json!({"type":"response.completed","response":{"output":[
                            {"id":"a","type":"message","content":[{"type":"output_text","text":"changed"}]}]}})
                    });
                    let (c, events) = run_with(
                        ResponsesSseConverter::new()
                            .with_phase_replay(Some(flavor))
                            .with_client_delivery(true, Some(scope("tenant", "session"))),
                        &turn,
                    );
                    assert_eq!(c.error_message().is_none(), valid);
                    let mut echoed = Vec::new();
                    for (kind, data) in events {
                        if kind == "content_block_start" {
                            echoed.push(data["content_block"].clone());
                        } else if kind == "content_block_delta" {
                            let block = &mut echoed[data["index"].as_u64().unwrap() as usize];
                            block["text"] = json!(format!(
                                "{}{}",
                                block["text"].as_str().unwrap(),
                                data["delta"]["text"].as_str().unwrap()
                            ));
                        }
                    }
                    assert_eq!(
                        echoed
                            .iter()
                            .map(|b| b["text"].as_str().unwrap())
                            .collect::<Vec<_>>(),
                        ["한", "middle", "글!"]
                    );
                    let mut body = json!({"messages":[{"role":"user","content":"start"},
                        {"role":"assistant","content":echoed},{"role":"user","content":"next"}]});
                    assert!(!scope("other", "session").restore(&mut body));
                    assert!(!scope("tenant", "other").restore(&mut body));
                    let session = scope("tenant", "session");
                    let mut joined = json!({"messages":[{"role":"assistant","content":[
                        {"type":"text","text":"한글!","llmux_phase":echoed[0]["llmux_phase"]}]}]});
                    assert!(
                        !session.restore(&mut joined),
                        "a fragment reference cannot attest the aggregate"
                    );
                    assert_eq!(session.restore(&mut body), valid);
                    if !valid {
                        continue;
                    }
                    assert_ne!(echoed[0]["llmux_phase"], echoed[2]["llmux_phase"]);
                    let aggregate = c.into_message_json().unwrap();
                    assert_eq!(aggregate["content"][0]["text"], "한글!");
                    let (wire, _) = build_responses_body(&body, &plan, flavor).unwrap();
                    assert!(!wire.to_string().contains("llmux_phase"));
                    for (i, (text, phase)) in [
                        ("한", "commentary"),
                        ("middle", "partial_answer"),
                        ("글!", "commentary"),
                    ]
                    .iter()
                    .enumerate()
                    {
                        assert_eq!(wire["input"][i + 1]["content"][0]["text"], *text);
                        assert_eq!(wire["input"][i + 1]["phase"], *phase);
                    }
                    let (foreign, _) = build_responses_body(&body, &plan, other).unwrap();
                    assert!(foreign["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|v| v.get("phase").is_none()));
                }
            }
        }
    }

    #[test]
    fn responses_return_path_streams_text_before_the_phase_arrives() {
        let mut c = ResponsesSseConverter::new()
            .with_phase_replay(Some(ResponsesFlavor::Grok))
            .with_indexed_return();
        let mut turn = text_only_turn();
        for f in &turn[..2] {
            c.on_event(&event(f));
        }
        let first = String::from_utf8(c.on_event(&event(&turn[2]))).unwrap();
        assert!(first.contains("hello"));
        let part = json!({"type":"response.content_part.done", "item_id":"msg_1",
                          "part":{"type":"output_text", "text":"hello"}});
        assert!(c.on_event(&event(&part)).is_empty());
        assert!(c.on_event(&event(&turn[3])).is_empty());
        turn[3]["item"]["phase"] = json!("partial_answer");
        turn[4]["response"]["output"] = json!([turn[3]["item"]]);
        let (_, events) = run_with(c, &turn[4..]);
        assert_eq!(
            types(&events),
            ["content_block_stop", "message_delta", "message_stop"]
        );
        assert_eq!(events[0].1["llmux_phase"], "grok:partial_answer");
    }

    #[test]
    fn indexed_text_with_a_phase_still_waits_for_a_missing_snapshot() {
        let mut frames = text_only_turn();
        frames[1]["item"]["phase"] = json!("final_answer");
        frames[2]["delta"] = json!("한");
        frames[4]["response"]["output"] = json!([{"type":"message","id":"msg_1",
            "content":[{"type":"output_text","text":"한글"}]}]);
        let (c, events) = run_with(
            ResponsesSseConverter::new()
                .with_phase_replay(Some(ResponsesFlavor::Grok))
                .with_indexed_return(),
            &frames,
        );
        assert_eq!(c.error_message(), None);
        assert_eq!(streamed_text(&events), "한글");
        assert_eq!(
            types(&events),
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert_eq!(
            find(&events, "content_block_stop")["llmux_phase"],
            "grok:final_answer"
        );
    }

    #[test]
    fn responses_return_path_late_phases_do_not_block_the_next_delta() {
        let mut c = ResponsesSseConverter::new()
            .with_phase_replay(Some(ResponsesFlavor::Grok))
            .with_indexed_return();
        for frame in &text_only_turn()[..4] {
            c.on_event(&event(frame));
        }
        // No announcement: the next item's first delta must itself open the block.
        let delta = json!({"type":"response.output_text.delta","item_id":"next","output_index":1,"delta":"world"});
        let live = String::from_utf8(c.on_event(&event(&delta))).unwrap();
        assert!(live.contains("world"), "second delta stalled: {live}");
        let mut next = json!({"id":"next","type":"message"});
        c.on_event(&event(
            &json!({"type":"response.output_item.done","item":next}),
        ));
        next["phase"] = json!("final_answer");
        let (_, events) = run_with(
            c,
            &[json!({"type":"response.completed","response":{"output":[
            next, {"id":"msg_1","type":"message","phase":"commentary"}]}})],
        );
        let stops: std::collections::BTreeMap<_, _> = events
            .iter()
            .filter(|(kind, _)| kind == "content_block_stop")
            .map(|(_, v)| (v["index"].as_u64().unwrap(), &v["llmux_phase"]))
            .collect();
        assert_eq!(stops.len(), 2);
        assert_eq!(stops[&0], "grok:commentary");
        assert_eq!(stops[&1], "grok:final_answer");
    }

    #[test]
    fn scoped_phase_streams_the_first_delta_then_binds_only_a_validated_snapshot() {
        for (where_seen, success) in [
            ("item", true),
            ("terminal", true),
            ("absent", true),
            ("item", false),
        ] {
            let cache = std::sync::Arc::new(LatePhases::default());
            let scope = || PhaseSession::new(cache.clone(), ("tenant".into(), "session".into()));
            let mut c = ResponsesSseConverter::new()
                .with_phase_replay(Some(ResponsesFlavor::Codex))
                .with_client_delivery(true, Some(scope()));
            let mut frames = text_only_turn();
            c.on_event(&event(&frames[0]));
            let start = parse_events(c.on_event(&event(&frames[1])));
            let mut text = find(&start, "content_block_start")["content_block"].clone();
            let first = String::from_utf8(c.on_event(&event(&frames[2]))).unwrap();
            assert!(first.contains("hello"), "must not wait for item.done");
            text["text"] = json!("hello");
            let reference = text["llmux_phase"].clone();
            assert!(reference.as_str().unwrap().starts_with("ref:"));
            let mut echo = json!({"messages":[{"role":"assistant","content":[text]}]});
            let mut item = frames[3]["item"].clone();
            item["phase"] = json!("commentary");
            if where_seen == "item" {
                frames[3]["item"] = item;
            } else if where_seen == "terminal" {
                frames[4]["response"]["output"] = json!([item]);
            }
            c.on_event(&event(&frames[3]));
            assert!(!scope().restore(&mut echo));
            if !success {
                frames[4]["type"] = json!("response.failed");
            }
            let (c, rest) = run_with(c, &frames[4..]);
            assert_eq!(c.error_message().is_none(), success);
            assert!(!types(&rest).contains(&"content_block_start"));
            let known = success && where_seen != "absent";
            assert_eq!(scope().restore(&mut echo), known);
            assert_eq!(
                echo["messages"][0]["content"][0]["llmux_phase"],
                if known {
                    json!("codex:commentary")
                } else {
                    reference
                }
            );
        }
    }

    #[test]
    fn confirmed_tools_stream_before_terminal_but_provisional_tools_wait() {
        for explicit in [false, true] {
            let mut c = ResponsesSseConverter::new().with_client_delivery(true, None);
            let mut frames = completed_with_tool_args("");
            if explicit {
                frames[3]["item"]["status"] = json!("completed");
            }
            for f in &frames[..3] {
                assert!(!String::from_utf8(c.on_event(&event(f)))
                    .unwrap()
                    .contains("content_block_start"));
            }
            let early = String::from_utf8(c.on_event(&event(&frames[3]))).unwrap();
            assert_eq!(early.contains("content_block_start"), explicit);
            assert_eq!(early.contains("content_block_stop"), explicit);
            let (c, rest) = run_with(c, &frames[4..]);
            assert_eq!(streamed_tool_calls(&rest).len(), usize::from(!explicit));
            assert_eq!(
                aggregate_tool_calls(&c.into_message_json().unwrap()),
                [("c1".into(), json!({}))]
            );
        }
    }

    #[test]
    fn review_cap_does_not_complete_an_untyped_snapshot() {
        let frames = completed_with_tool_args(r#"{"x":1}"#);
        let mut cap = incomplete_event(Some("max_output_tokens"));
        cap["response"]["output"] = json!([{"id":"fc_1","arguments":frames[2]["delta"]}]);
        let (c, events) = run(&[
            frames[1].clone(),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"x\":"}),
            cap,
        ]);
        assert!(serde_json::from_str::<Value>(&partial_json(&events, 0)).is_err());
        assert!(aggregate_tool_calls(&c.into_message_json().unwrap()).is_empty());
    }

    fn terminal_batches(output: Value) -> [Value; 2] {
        let mut cap = incomplete_event(Some("max_output_tokens"));
        cap["response"]["output"] = output.clone();
        [
            cap,
            json!({"type":"response.completed","response":{"output":output}}),
        ]
    }

    fn assert_rejected_before_delivery(frames: &[Value]) {
        let (c, events) = run_with(
            ResponsesSseConverter::new().with_client_delivery(true, None),
            frames,
        );
        assert_eq!(streamed_tool_calls(&events), [], "{frames:?}");
        assert!(!types(&events).contains(&"message_stop"), "{frames:?}");
        assert_eq!(types(&events).last(), Some(&"error"), "{frames:?}");
        assert!(c.into_message_json().is_none());
    }

    #[test]
    fn ownership_sparse_deltas_wait_for_an_explicit_bridge() {
        let f = two_tool_calls();
        for by_index in [true, false] {
            let mut open = f[1].clone();
            let mut delta = f[2].clone();
            if by_index {
                open.as_object_mut().unwrap().remove("output_index");
                delta.as_object_mut().unwrap().remove("item_id");
            } else {
                open["item"].as_object_mut().unwrap().remove("id");
                delta.as_object_mut().unwrap().remove("output_index");
            }
            delta["delta"] = json!(r#"{"command":"#);
            let mut more = delta.clone();
            more["delta"] = json!(r#""l"#);
            let mut done = f[3].clone();
            done["item"]["status"] = json!("completed");
            let mut frames = vec![open, delta, more, done.clone(), done, f[7].clone()];
            for hold in [true, false] {
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(hold, None),
                    &frames,
                );
                assert_eq!(c.error_message(), None);
                assert_eq!(streamed_tool_calls(&events).len(), 1);
                assert_eq!(partial_json(&events, 0), f[2]["delta"]);
                assert_eq!(
                    aggregate_tool_calls(&c.into_message_json().unwrap()),
                    [("c1".into(), json!({"command":"ls"}))]
                );
            }
            frames[2]["delta"] = json!(r#""wrong"#);
            assert_rejected_before_delivery(&frames);
        }
    }

    #[test]
    fn ownership_interleaved_sparse_arguments_keep_byte_and_call_order() {
        let mut f = two_tool_calls();
        f[1].as_object_mut().unwrap().remove("output_index");
        f[4].as_object_mut().unwrap().remove("output_index");
        let snapshot = json!({"type":"response.function_call_arguments.done",
            "output_index":1,"arguments":f[5]["delta"]});
        let (c, events) = run_with(
            ResponsesSseConverter::new().with_client_delivery(true, None),
            &[
                f[1].clone(),
                f[4].clone(),
                json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{"}),
                json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":r#"{"command":"l"#}),
                snapshot.clone(),
                snapshot,
                json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":r#"s"}"#}),
                f[6].clone(),
                f[3].clone(),
                f[7].clone(),
            ],
        );
        assert_eq!(c.error_message(), None);
        assert_eq!(partial_json(&events, 0), f[2]["delta"]);
        assert_eq!(partial_json(&events, 1), f[5]["delta"]);
        assert_eq!(
            aggregate_tool_calls(&c.into_message_json().unwrap()),
            [
                ("c1".into(), json!({"command":"ls"})),
                ("c2".into(), json!({"path":"/a"}))
            ]
        );
    }

    #[test]
    fn ownership_sequential_delta_observes_queued_closes_at_receipt() {
        let f = two_tool_calls();
        let mut start = f[1].clone();
        start.as_object_mut().unwrap().remove("output_index");
        let mut frames = vec![
            start,
            json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":f[2]["delta"]}),
            json!({"type":"response.output_item.done","item":{"call_id":"c1"}}),
            f[4].clone(),
            json!({"type":"response.function_call_arguments.delta","delta":f[5]["delta"]}),
            // This call did not exist when the anonymous bytes arrived.
            json!({"type":"response.output_item.added","item":{"type":"function_call","name":"Read","call_id":"c3"}}),
        ];
        for status in [None, Some("completed")] {
            if let Some(status) = status {
                frames[2]["item"]["status"] = json!(status);
            }
            for end in terminal_batches(json!([
                {"id":"fc_1","output_index":0,"status":"completed"},
                {"call_id":"c2","status":"completed"},
                {"call_id":"c3","status":"completed","arguments":"{}"},
            ])) {
                let mut good = frames.clone();
                good.push(end);
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(true, None),
                    &good,
                );
                assert_eq!(c.error_message(), None);
                assert_eq!(partial_json(&events, 0), f[2]["delta"]);
                assert_eq!(partial_json(&events, 1), f[5]["delta"]);
                assert_eq!(partial_json(&events, 2), "{}");
                assert_eq!(
                    aggregate_tool_calls(&c.into_message_json().unwrap()),
                    [
                        ("c1".into(), json!({"command":"ls"})),
                        ("c2".into(), json!({"path":"/a"})),
                        ("c3".into(), json!({})),
                    ]
                );
                let mut ambiguous = good.clone();
                ambiguous.remove(2);
                assert_rejected_before_delivery(&ambiguous);
                let mut early = good.clone();
                early.swap(3, 4);
                assert_rejected_before_delivery(&early);
                let mut retry = good.clone();
                retry[4] = json!({"type":"response.function_call_arguments.done","arguments":f[2]["delta"]});
                assert_rejected_before_delivery(&retry);
                good[4]["name"] = json!("Bash");
                assert_rejected_before_delivery(&good);
            }
        }
    }

    #[test]
    fn ownership_terminal_only_call_does_not_take_an_announced_slot() {
        let open = json!({"type":"response.output_item.added",
            "item":{"type":"function_call","name":"Read","call_id":"c1"}});
        for end in terminal_batches(json!([
            {"type":"function_call","name":"Read","call_id":"c2","arguments":"{\"n\":2}","status":"completed"},
            {"type":"function_call","call_id":"c1","arguments":"{\"n\":1}","status":"completed"}
        ])) {
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(true, None),
                &[open.clone(), end],
            );
            assert_eq!(c.error_message(), None);
            assert_eq!(
                streamed_tool_calls(&events),
                [("c1".into(), "Read".into()), ("c2".into(), "Read".into())]
            );
            assert_eq!(partial_json(&events, 0), r#"{"n":1}"#);
            assert_eq!(partial_json(&events, 1), r#"{"n":2}"#);
            assert_eq!(
                aggregate_tool_calls(&c.into_message_json().unwrap()),
                [("c1".into(), json!({"n":1})), ("c2".into(), json!({"n":2}))]
            );
        }
    }

    #[test]
    fn sparse_text_id_close_can_confirm_its_own_bytes_but_not_an_unrelated_prefix() {
        let empty = json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","phase":"commentary"}});
        let delta = json!({"type":"response.output_text.delta","item_id":"x","delta":"fi"});
        let close = json!({"type":"response.output_item.done","item":{"type":"message","id":"x","phase":"final_answer"}});
        for end in [
            incomplete_event(Some("max_output_tokens")),
            json!({"type":"response.completed"}),
        ] {
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_phase_replay(Some(ResponsesFlavor::Grok)),
                &[empty.clone(), delta.clone(), close.clone(), end.clone()],
            );
            assert_eq!(c.error_message(), None);
            assert_eq!(streamed_text(&events), "fi");
            let m = c.into_message_json().unwrap();
            assert_eq!(m["content"][0]["llmux_phase"], "grok:commentary");
            assert_eq!(m["content"][1]["llmux_phase"], "grok:final_answer");
            assert_eq!(m["content"][1]["text"], "fi");
            assert_rejected_before_delivery(&[empty.clone(), delta.clone(), end.clone()]);
            let other =
                json!({"type":"response.output_text.delta","output_index":0,"delta":"other"});
            assert_rejected_before_delivery(&[other, delta.clone(), close.clone(), end]);
        }
    }

    #[test]
    fn sparse_text_keeps_a_separate_snapshot_after_the_only_candidate_gets_another_id() {
        let x = json!({"type":"message","id":"x","phase":"commentary","content":[{"type":"output_text","text":"a"}]});
        let close_x = json!({"type":"response.output_item.done","output_index":0,"item":x});
        let close_y = json!({"type":"response.output_item.done","item":{"type":"message","id":"y","phase":"final_answer","content":[{"type":"output_text","text":"bb"}]}});
        let a = json!({"type":"response.output_text.delta","output_index":0,"delta":"a"});
        let b = json!({"type":"response.output_text.delta","item_id":"y","delta":"b"});
        let mut bad = close_y.clone();
        bad["item"]["content"][0]["text"] = json!("wrong");
        for end in [
            json!({"type":"response.completed"}),
            incomplete_event(Some("max_output_tokens")),
            json!({"type":"response.completed","response":{"output":[x]}}),
        ] {
            for (first, second) in [(&close_x, &close_y), (&close_y, &close_x)] {
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_phase_replay(Some(ResponsesFlavor::Grok)),
                    &[
                        a.clone(),
                        b.clone(),
                        first.clone(),
                        second.clone(),
                        end.clone(),
                    ],
                );
                assert_eq!(c.error_message(), None);
                assert_eq!(streamed_text(&events), "abb");
                assert_closed_blocks(&events);
                assert_eq!(
                    c.into_message_json().unwrap()["content"],
                    json!([
                        {"type":"text","text":"a","llmux_phase":"grok:commentary"},
                        {"type":"text","text":"bb","llmux_phase":"grok:final_answer"},
                    ])
                );
            }
            assert_rejected_before_delivery(&[
                a.clone(),
                b.clone(),
                close_x.clone(),
                bad.clone(),
                end,
            ]);
        }
    }

    #[test]
    fn sparse_text_keeps_its_place_before_later_messages_and_tools() {
        let a = json!({"type":"response.output_text.delta","output_index":0,"delta":"a"});
        let b = json!({"type":"response.output_text.delta","item_id":"y","delta":"b"});
        let close = |id: &str, text: &str| json!({"type":"response.output_item.done","item":{"type":"message","id":id,"content":[{"type":"output_text","text":text}]}});
        let mut x = close("x", "a");
        x["output_index"] = json!(0);
        let y = close("y", "b");
        let mut z = close("z", "c");
        z["output_index"] = json!(2);
        let tool = json!({"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","id":"f","call_id":"c","name":"Read","arguments":"{}","status":"completed"}});
        for last in [&z, &tool] {
            for order in [[&x, &y, last], [last, &y, &x], [&y, last, &x]] {
                for end in [
                    json!({"type":"response.completed"}),
                    incomplete_event(Some("max_output_tokens")),
                ] {
                    let frames = [
                        a.clone(),
                        b.clone(),
                        order[0].clone(),
                        order[1].clone(),
                        order[2].clone(),
                        end,
                    ];
                    let (c, events) = run_with(
                        ResponsesSseConverter::new().with_client_delivery(true, None),
                        &frames,
                    );
                    assert_eq!(c.error_message(), None);
                    assert_closed_blocks(&events);
                    let m = c.into_message_json().unwrap();
                    assert_eq!(m["content"][0]["text"], "a");
                    assert_eq!(m["content"][1]["text"], "b", "{frames:?}");
                    if last == &tool {
                        assert_eq!(m["content"][2]["id"], "c");
                        let start = events
                            .iter()
                            .find(|(_, v)| v["content_block"]["type"] == "tool_use")
                            .unwrap();
                        assert_eq!(start.1["index"], 2);
                        assert_eq!(streamed_text(&events), "ab");
                    } else {
                        assert_eq!(m["content"][2]["text"], "c");
                        assert_eq!(streamed_text(&events), "abc");
                    }
                }
            }
        }
    }

    #[test]
    fn announced_text_cannot_overtake_a_linked_sibling_waiting_for_the_wire() {
        let (c, events) = run(&[
            json!({"type":"response.output_text.delta","output_index":0,"delta":"a"}),
            json!({"type":"response.output_text.delta","item_id":"y","delta":"b"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"type":"message","id":"y","content":[{"type":"output_text","text":"b"}]}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"message","id":"z"}}),
            json!({"type":"response.output_item.done","output_index":2,"item":{"type":"message","id":"z","content":[{"type":"output_text","text":"c"}]}}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"x","content":[{"type":"output_text","text":"a"}]}}),
            json!({"type":"response.completed"}),
        ]);
        assert_eq!(c.error_message(), None);
        assert_closed_blocks(&events);
        assert_eq!(streamed_text(&events), "abc");
        assert_eq!(c.into_message_json().unwrap()["content"][1]["text"], "b");
    }

    #[test]
    fn late_start_keeps_the_position_of_the_first_deferred_byte() {
        let (c, events) = run(&[
            json!({"type":"response.output_text.delta","output_index":0,"delta":"a"}),
            json!({"type":"response.output_text.delta","item_id":"y","delta":"b"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"x","content":[{"type":"output_text","text":"a"}]}}),
            json!({"type":"response.output_item.done","output_index":2,"item":{"type":"message","id":"z","content":[{"type":"output_text","text":"c"}]}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message"}}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"type":"message","id":"y","content":[{"type":"output_text","text":"b"}]}}),
            json!({"type":"response.completed"}),
        ]);
        assert_eq!(c.error_message(), None);
        assert_closed_blocks(&events);
        assert_eq!(streamed_text(&events), "abc");
        assert_eq!(c.into_message_json().unwrap()["content"][1]["text"], "b");
    }

    #[test]
    fn sparse_text_validates_a_late_announcement_in_receipt_order() {
        let prefix = [
            json!({"type":"response.output_text.delta","output_index":0,"delta":"a"}),
            json!({"type":"response.output_text.delta","item_id":"y","delta":"b"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"x","content":[{"type":"output_text","text":"a"}]}}),
            json!({"type":"response.output_item.done","output_index":2,"item":{"type":"message","id":"z","content":[{"type":"output_text","text":"c"}]}}),
        ];
        let announcement = |s: &str| json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message","content":[{"type":"output_text","text":s}]}});
        let close = json!({"type":"response.output_item.done","output_index":1,"item":{"type":"message","content":[{"type":"output_text","text":"bc"}]}});
        for linked in [true, false] {
            let mut finish = close.clone();
            if linked {
                finish["item"]["id"] = json!("y");
            }
            let mut frames = prefix.to_vec();
            frames.extend([
                announcement("b"),
                announcement("b"),
                finish,
                json!({"type":"response.completed"}),
            ]);
            let (c, events) = run(&frames);
            assert_eq!(c.error_message(), None, "{frames:?}");
            assert_closed_blocks(&events);
            assert_eq!(streamed_text(&events), "abcc");
            assert_eq!(c.into_message_json().unwrap()["content"][1]["text"], "bc");
            frames[5] = announcement("bad");
            assert_rejected_before_delivery(&frames);
        }
    }

    #[test]
    fn replayed_text_keeps_both_addresses_when_a_late_start_names_only_one() {
        let first = json!({"type":"response.output_text.delta","delta":"a"});
        let both =
            json!({"type":"response.output_text.delta","item_id":"y","output_index":1,"delta":"b"});
        for (start, other) in [
            (json!({"id":"y"}), json!({"id":"f","output_index":1})),
            (
                json!({"output_index":1}),
                json!({"id":"y","output_index":2}),
            ),
        ] {
            let mut message = start;
            message["type"] = json!("message");
            let added = json!({"type":"response.output_item.added","item":message});
            let mut call = json!({"type":"function_call","call_id":"bad","name":"Read","arguments":"{}","status":"completed"});
            call["id"] = other["id"].clone();
            call["output_index"] = other["output_index"].clone();
            for end in terminal_batches(json!([call])) {
                assert_rejected_before_delivery(&[first.clone(), both.clone(), added.clone(), end]);
            }
        }
    }

    #[test]
    fn sparse_text_checks_both_queued_snapshots_before_joining_late_aliases() {
        let a = json!({"type":"response.output_text.delta","output_index":0,"delta":"a"});
        let b = json!({"type":"response.output_text.delta","item_id":"y","delta":"b"});
        let x = json!({"type":"response.output_item.done","output_index":0,"item":{"id":"x","type":"message","content":[{"type":"output_text","text":"a"}]}});
        let c = json!({"type":"response.output_text.delta","output_index":2,"delta":"c"});
        let y = json!({"type":"response.output_text.done","item_id":"y","text":"b"});
        let z = json!({"type":"response.output_text.done","output_index":2,"text":"c"});
        let joined = json!({"type":"response.output_text.done","output_index":2,"text":"bc"});
        for announced in [true, false] {
            let mut prefix = vec![a.clone(), b.clone(), x.clone()];
            if announced {
                prefix.push(json!({"type":"response.output_item.added","output_index":2,"item":{"type":"message"}}));
            }
            for (frames, expected) in [
                (vec![y.clone(), z.clone()], vec!["a", "b", "c"]),
                (vec![c.clone(), joined.clone()], vec!["a", "bc"]),
            ] {
                let mut turn = prefix.clone();
                turn.extend(frames);
                turn.push(json!({"type":"response.completed"}));
                let (converter, wire) = run(&turn);
                assert_eq!(converter.error_message(), None, "{turn:?}");
                assert_eq!(streamed_text(&wire), "abc");
                let message = converter.into_message_json().unwrap();
                let texts: Vec<_> = message["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|part| part["text"].as_str().unwrap())
                    .collect();
                assert_eq!(texts, expected);
            }
        }
    }

    #[test]
    fn sparse_text_compact_or_absent_output_needs_one_corroborating_snapshot() {
        let x =
            json!({"type":"message","id":"x","content":[{"type":"output_text","text":"first"}]});
        let y = json!({"type":"message","id":"y","content":x["content"]});
        let start = json!({"type":"response.output_text.delta","item_id":"x","delta":"fi"});
        let other = json!({"type":"response.output_text.delta","item_id":"y","delta":"fi"});
        let suffix = json!({"type":"response.output_text.delta","output_index":4,"delta":"rs"});
        let bad = json!({"type":"response.output_text.delta","output_index":4,"delta":"zz"});
        let finish = json!({"type":"response.output_text.done","output_index":4,"text":"first"});
        for end in terminal_batches(json!([x])) {
            let (c, events) = run(&[start.clone(), suffix.clone(), end.clone()]);
            assert_eq!(c.error_message(), None);
            assert_eq!(streamed_text(&events), "first");
            assert_eq!(
                c.into_message_json().unwrap()["content"],
                json!([{"type":"text","text":"first"}])
            );
            assert_rejected_before_delivery(&[start.clone(), bad.clone(), end]);
        }
        for end in terminal_batches(json!([x, y])) {
            assert_rejected_before_delivery(&[
                start.clone(),
                other.clone(),
                suffix.clone(),
                end.clone(),
            ]);
            let (c, events) = run(&[start.clone(), other.clone(), end]);
            assert_eq!(streamed_text(&events), "firstfirst");
            assert_eq!(
                c.into_message_json().unwrap()["content"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }
        let no_output = json!({"type":"response.completed"});
        let (c, events) = run(&[start.clone(), suffix.clone(), finish, no_output.clone()]);
        assert_eq!(streamed_text(&events), "first");
        assert_eq!(
            c.into_message_json().unwrap()["content"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_rejected_before_delivery(&[start, suffix, no_output]);
    }

    #[test]
    fn sparse_text_waits_for_a_real_bridge_even_after_a_part_snapshot() {
        let start =
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message"}});
        let delta = json!({"type":"response.output_text.delta","item_id":"x","delta":"fi"});
        let msg =
            json!({"type":"message","id":"x","content":[{"type":"output_text","text":"first"}]});
        let finish = json!({"type":"response.output_item.done","output_index":0,"item":msg});
        for mid in [
            json!({"type":"response.output_text.done","item_id":"x","text":"first"}),
            json!({"type":"response.content_part.done","item_id":"x","part":msg["content"][0]}),
            json!({"type":"response.output_item.done","item":{"type":"message","id":"x"}}),
        ] {
            let prefix = [start.clone(), delta.clone(), mid.clone()];
            for end in terminal_batches(json!([msg])) {
                let mut frames = prefix.to_vec();
                frames.extend([finish.clone(), end]);
                let (c, events) = run(&frames);
                assert_eq!(c.error_message(), None, "{mid:?}");
                assert_eq!(streamed_text(&events), "first");
                assert_eq!(
                    c.into_message_json().unwrap()["content"],
                    json!([{"type":"text","text":"first"}])
                );
            }
            let mut invalid = prefix.to_vec();
            invalid.extend([
                delta.clone(),
                finish.clone(),
                json!({"type":"response.completed"}),
            ]);
            assert_rejected_before_delivery(&invalid);
        }
    }

    #[test]
    fn sparse_tool_cap_preserves_text_without_guessing_an_unlinked_prefix() {
        let mut f = two_tool_calls();
        f[1].as_object_mut().unwrap().remove("output_index");
        let separate =
            json!({"type":"response.function_call_arguments.delta","output_index":4,"delta":"{"});
        let text = json!({"type":"message","id":"reply","content":[{"type":"output_text","text":"partial"}]});
        for terminal_only in [true, false] {
            let mut cap = incomplete_event(Some("max_output_tokens"));
            let mut frames = vec![f[1].clone(), separate.clone()];
            if terminal_only {
                cap["response"]["output"] = json!([text]);
            } else {
                frames.push(json!({"type":"response.output_text.delta","item_id":"reply","delta":"partial"}));
            }
            frames.push(cap.clone());
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(true, None),
                &frames,
            );
            assert_eq!(c.error_message(), None);
            assert_eq!(streamed_text(&events), "partial");
            assert!(streamed_tool_calls(&events).is_empty());
            let m = c.into_message_json().unwrap();
            assert_eq!(m["stop_reason"], "max_tokens");
            assert_eq!(m["content"], json!([{"type":"text","text":"partial"}]));
            *frames.last_mut().unwrap() = f[7].clone();
            assert_rejected_before_delivery(&frames);
            cap["response"]["output"] = json!([{"output_index":4,"type":"message","id":"other"}]);
            *frames.last_mut().unwrap() = cap;
            assert_rejected_before_delivery(&frames);
        }
    }

    #[test]
    fn sparse_tool_item_close_ends_delta_routing_before_final_arguments() {
        let f = two_tool_calls();
        for status in [Some("completed"), None] {
            let mut close = json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1"}});
            if let Some(s) = status {
                close["item"]["status"] = json!(s);
            }
            let loose =
                json!({"type":"response.function_call_arguments.delta","delta":f[5]["delta"]});
            let end = json!({"type":"response.completed","response":{"output":[f[3]["item"],f[6]["item"]]}});
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(true, None),
                &[
                    f[1].clone(),
                    close.clone(),
                    f[4].clone(),
                    loose.clone(),
                    end.clone(),
                ],
            );
            assert_eq!(c.error_message(), None);
            assert_eq!(partial_json(&events, 0), f[2]["delta"]);
            assert_eq!(partial_json(&events, 1), f[5]["delta"]);
            assert_eq!(
                aggregate_tool_calls(&c.into_message_json().unwrap()).len(),
                2
            );
            assert_rejected_before_delivery(&[
                f[1].clone(),
                close.clone(),
                f[2].clone(),
                end.clone(),
            ]);
            assert_rejected_before_delivery(&[f[1].clone(), f[4].clone(), loose, end]);
        }
    }

    #[test]
    fn sparse_text_does_not_claim_an_independent_empty_message() {
        let x =
            json!({"type":"message","id":"x","content":[{"type":"output_text","text":"first"}]});
        let y =
            json!({"type":"message","id":"y","content":[{"type":"output_text","text":"second"}]});
        let x0 = json!({"type":"response.output_item.done","output_index":0,"item":x});
        let y1 = json!({"type":"response.output_item.done","output_index":1,"item":y});
        let zero =
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message"}});
        for frames in [
            vec![
                zero.clone(),
                json!({"type":"response.output_text.delta","item_id":"y","delta":"se"}),
                y1.clone(),
                x0.clone(),
            ],
            vec![
                json!({"type":"response.output_item.added","item":{"type":"message","id":"x"}}),
                json!({"type":"response.output_text.delta","output_index":1,"delta":"se"}),
                y1.clone(),
                x0.clone(),
            ],
            vec![
                zero.clone(),
                json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message"}}),
                json!({"type":"response.output_text.delta","item_id":"x","delta":"fi"}),
                x0.clone(),
                y1.clone(),
            ],
        ] {
            for end in terminal_batches(json!([x, y])) {
                let mut turn = frames.clone();
                turn.push(end);
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(true, None),
                    &turn,
                );
                assert_eq!(c.error_message(), None, "{turn:?}");
                assert_eq!(streamed_text(&events), "firstsecond", "{turn:?}");
                assert_eq!(
                    c.into_message_json().unwrap()["content"],
                    json!([{"type":"text","text":"first"},{"type":"text","text":"second"}])
                );
            }
        }
    }

    #[test]
    fn sparse_text_replays_both_addresses_in_arrival_order() {
        let x =
            json!({"type":"message","id":"x","content":[{"type":"output_text","text":"first"}]});
        let prefix = json!({"type":"response.output_text.delta","output_index":0,"delta":"f"});
        let more = json!({"type":"response.output_text.delta","item_id":"x","delta":"i"});
        for frames in [
            vec![
                json!({"type":"response.output_text.delta","delta":"f"}),
                more.clone(),
                json!({"type":"response.output_item.done","item":x}),
            ],
            vec![
                prefix.clone(),
                more.clone(),
                json!({"type":"response.output_text.delta","output_index":0,"delta":"r"}),
                json!({"type":"response.output_text.delta","item_id":"x","delta":"s"}),
                json!({"type":"response.output_item.done","output_index":0,"item":x}),
            ],
            vec![
                prefix.clone(),
                more.clone(),
                json!({"type":"response.output_text.delta","item_id":"x","output_index":0,"delta":"r"}),
            ],
        ] {
            for end in terminal_batches(json!([x])) {
                let mut turn = frames.clone();
                turn.push(end);
                let (c, events) = run(&turn);
                assert_eq!(c.error_message(), None, "{turn:?}");
                assert_eq!(streamed_text(&events), "first");
                assert_eq!(
                    c.into_message_json().unwrap()["content"],
                    json!([{"type":"text","text":"first"}])
                );
            }
        }
        let call = json!({"type":"response.output_item.done","item":{"type":"function_call","id":"x","call_id":"call","name":"Read","arguments":"{}","status":"completed"}});
        assert_rejected_before_delivery(&[prefix.clone(), more.clone(), call]);
        let bad = json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"x","content":[{"type":"output_text","text":"foo"}]}});
        assert_rejected_before_delivery(&[prefix, more, bad]);
    }

    #[test]
    fn sparse_text_close_can_still_receive_the_first_snapshot_but_not_more_deltas() {
        let mut f = text_only_turn();
        f[2]["delta"] = json!("한");
        let final_item =
            json!({"type":"message","id":"msg_1","content":[{"type":"output_text","text":"한글"}]});
        for end in terminal_batches(json!([final_item])) {
            f[4] = end;
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(true, None),
                &f,
            );
            assert_eq!(c.error_message(), None);
            assert_eq!(streamed_text(&events), "한글");
            assert_eq!(
                types(&events)
                    .iter()
                    .filter(|&&ty| ty == "content_block_start")
                    .count(),
                1
            );
            assert_eq!(
                c.into_message_json().unwrap()["content"],
                json!([{"type":"text","text":"한글"}])
            );
            let mut illegal = f.clone();
            illegal.insert(
                4,
                json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"글"}),
            );
            assert_rejected_before_delivery(&illegal);
            let mut frozen = f.clone();
            frozen[3]["item"]["content"] = json!([{"type":"output_text","text":"한"}]);
            assert_rejected_before_delivery(&frozen);
        }
    }

    #[test]
    fn sparse_text_addresses_join_one_open_message_not_a_different_explicit_id() {
        let final_item =
            json!({"type":"message","id":"m","content":[{"type":"output_text","text":"hello"}]});
        let delta = json!({"type":"response.output_text.delta","delta":"hel"});
        let done = json!({"type":"response.output_item.done","output_index":4,"item":final_item});
        for prefix in [
            vec![
                delta.clone(),
                json!({"type":"response.output_text.done","item_id":"m","text":"hello"}),
            ],
            vec![delta.clone(), done.clone()],
            vec![
                json!({"type":"response.output_item.added","output_index":4,"item":{"type":"message"}}),
                json!({"type":"response.output_text.delta","item_id":"m","delta":"hel"}),
                done.clone(),
            ],
            vec![
                json!({"type":"response.output_item.added","item":{"id":"m","type":"message"}}),
                json!({"type":"response.output_text.delta","output_index":4,"delta":"hel"}),
                done.clone(),
            ],
        ] {
            for end in terminal_batches(json!([final_item])) {
                let mut frames = prefix.clone();
                frames.push(end);
                let (c, events) = run(&frames);
                assert_eq!(c.error_message(), None, "{frames:?}");
                assert_eq!(streamed_text(&events), "hello");
                assert_eq!(
                    c.into_message_json().unwrap()["content"],
                    json!([{"type":"text","text":"hello"}])
                );
            }
        }
        let (c, events) = run(&[
            json!({"type":"response.output_text.delta","item_id":"other","delta":"hel"}),
            done,
            json!({"type":"response.completed"}),
        ]);
        assert_eq!(streamed_text(&events), "helhello");
        assert_eq!(
            c.into_message_json().unwrap()["content"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn sparse_text_survives_reasoning_and_a_retried_anonymous_close() {
        let delta = json!({"type":"response.output_text.delta","delta":"he"});
        let last = json!({"type":"response.output_text.delta","delta":"llo"});
        let message = json!({"type":"message","content":[{"type":"output_text","text":"hello"}]});
        let done = json!({"type":"response.output_item.done","item":message});
        let reasoning =
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r","delta":"why"});
        let (c, events) = run(&[
            delta,
            reasoning,
            last,
            json!({"type":"response.completed","response":{"output":[message]}}),
        ]);
        assert_eq!(streamed_text(&events), "hello");
        let body = c.into_message_json().unwrap();
        assert_eq!(body["content"][0]["text"], "hello");
        assert_eq!(body["content"][1]["thinking"], "why");
        let added = json!({"type":"response.output_item.added","item":{"type":"message"}});
        let (c, events) = run(&[
            added.clone(),
            done.clone(),
            done.clone(),
            added,
            done,
            json!({"type":"response.completed"}),
        ]);
        assert_eq!(streamed_text(&events), "hellohello");
        assert_eq!(
            c.into_message_json().unwrap()["content"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn sparse_text_cap_discards_uncorroborated_partial_arguments_but_not_text() {
        let mut f = two_tool_calls();
        f[1]["item"]["name"] = json!("Read");
        let mut cap = incomplete_event(Some("max_output_tokens"));
        let text =
            json!({"type":"message","id":"m","content":[{"type":"output_text","text":"partial"}]});
        cap["response"]["output"] = json!([text,{"type":"function_call","name":"Read","call_id":"c2","status":"incomplete","arguments":"{"}]);
        let (c, events) = run_with(
            ResponsesSseConverter::new().with_client_delivery(true, None),
            &[f[1].clone(), f[4].clone(), cap.clone()],
        );
        assert_eq!(streamed_text(&events), "partial");
        assert!(streamed_tool_calls(&events).is_empty());
        let body = c.into_message_json().unwrap();
        assert_eq!(body["stop_reason"], "max_tokens");
        assert!(aggregate_tool_calls(&body).is_empty());
        cap["response"]["output"][1]["id"] = json!("fc_1");
        assert_rejected_before_delivery(&[f[1].clone(), f[4].clone(), cap]);
    }

    #[test]
    fn ownership_anonymous_snapshot_finishes_addressed_text_once() {
        let delta = json!({"type":"response.output_text.delta","item_id":"m","delta":"hello"});
        for text in ["hello", "hello!"] {
            for end in terminal_batches(
                json!([{"type":"message","content":[{"type":"output_text","text":text}]}]),
            ) {
                let (c, events) = run(&[delta.clone(), end]);
                assert_eq!(streamed_text(&events), text);
                assert_eq!(
                    c.into_message_json().unwrap()["content"],
                    json!([{"type":"text","text":text}])
                );
            }
        }
    }

    #[test]
    fn ownership_ambiguous_text_is_not_replayed_as_a_third_message() {
        for end in terminal_batches(
            json!([{"type":"message","content":[{"type":"output_text","text":"hi"}]}]),
        ) {
            let (c, events) = run(&[
                json!({"type":"response.output_text.delta","item_id":"a","delta":"hi"}),
                json!({"type":"response.output_text.delta","item_id":"b","delta":"hi"}),
                end,
            ]);
            assert_eq!(types(&events).last(), Some(&"error"));
            assert!(c.into_message_json().is_none());
        }
    }

    #[test]
    fn ownership_unaddressed_retry_cannot_supply_a_parallel_call() {
        let args = r#"{"file_path":"one"}"#;
        for name in ["Read", "Delete"] {
            for retry in [
                json!({"type":"response.function_call_arguments.done","arguments":args}),
                json!({"type":"response.output_item.done","item":{"type":"function_call","arguments":args}}),
            ] {
                assert_rejected_before_delivery(&[
                    json!({"type":"response.output_item.added","item":{"type":"function_call","call_id":"a","name":"Read"}}),
                    json!({"type":"response.output_item.added","item":{"type":"function_call","call_id":"b","name":name}}),
                    json!({"type":"response.function_call_arguments.done","call_id":"a","arguments":args}),
                    json!({"type":"response.output_item.done","item":{"type":"function_call","call_id":"a"}}),
                    retry,
                    json!({"type":"response.output_item.done","item":{"type":"function_call","call_id":"b","status":"completed"}}),
                    json!({"type":"response.completed"}),
                ]);
            }
        }
    }

    #[test]
    fn ownership_ignored_item_cannot_become_a_tool() {
        let ignored = json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"web_search_call","id":"x"}});
        let mut call = json!({"type":"function_call","id":"x","name":"Read","call_id":"c",
            "status":"completed","arguments":"{}"});
        for alias in ["id", "output_index"] {
            if alias == "output_index" {
                call["id"] = json!("new");
                call["output_index"] = json!(0);
            }
            for end in terminal_batches(json!([call])) {
                assert_rejected_before_delivery(&[ignored.clone(), end]);
            }
            assert_rejected_before_delivery(&[
                ignored.clone(),
                json!({"type":"response.output_item.done","item":call}),
                json!({"type":"response.completed"}),
            ]);
        }
    }

    #[test]
    fn ownership_compact_terminal_keeps_signed_reasoning_and_its_call() {
        let f = two_tool_calls();
        let reasoning = json!({"type":"reasoning","id":"r","encrypted_content":"opaque"});
        let announced = json!({"type":"reasoning","id":"r","encrypted_content":"announced"});
        for identity in [
            json!({"type":"function_call","id":"fc_2"}),
            json!({"call_id":"c2"}),
        ] {
            let mut call = identity;
            call["status"] = json!("completed");
            call["arguments"] = f[5]["delta"].clone();
            for end in terminal_batches(json!([call])) {
                let (c, events) = run_with(
                    ResponsesSseConverter::new()
                        .with_reasoning_replay(Some(ResponsesFlavor::Codex))
                        .with_client_delivery(true, None),
                    &[
                        json!({"type":"response.output_item.added","output_index":0,"item":announced}),
                        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                        f[4].clone(),
                        end,
                    ],
                );
                assert_eq!(c.error_message(), None);
                assert_eq!(
                    events
                        .iter()
                        .filter(|(_, v)| v["delta"]["type"] == "signature_delta")
                        .count(),
                    1
                );
                assert_eq!(partial_json(&events, 1), f[5]["delta"]);
                let msg = c.into_message_json().unwrap();
                assert_eq!(msg["content"][0]["signature"], "llmux-rs1:codex:opaque");
                assert_eq!(
                    aggregate_tool_calls(&msg),
                    [("c2".into(), json!({"path":"/a"}))]
                );
            }
        }
    }

    /// The finished item signs the block, in front of what follows. The
    /// announced copy counts only when no other one comes.
    #[test]
    fn reasoning_is_signed_by_its_finished_item() {
        let item = |encrypted: Option<&str>| {
            let mut item = json!({"type":"reasoning","id":"r","summary":[]});
            if let Some(encrypted) = encrypted {
                item["encrypted_content"] = json!(encrypted);
            }
            item
        };
        let added = |encrypted| json!({"type":"response.output_item.added","output_index":0,"item":item(encrypted)});
        let done = |encrypted| json!({"type":"response.output_item.done","output_index":0,"item":item(encrypted)});
        let why = json!({"type":"response.reasoning_summary_text.delta","item_id":"r","output_index":0,
            "summary_index":0,"delta":"why"});
        let why_done = json!({"type":"response.reasoning_summary_part.done","item_id":"r","output_index":0,
            "summary_index":0,"part":{"type":"summary_text","text":"why"}});
        let so = json!({"type":"response.reasoning_summary_text.delta","item_id":"r","output_index":0,
            "summary_index":1,"delta":"so"});
        let text = json!({"type":"response.output_text.delta","item_id":"m","output_index":1,"delta":"hi"});
        let end = |output: Value| json!({"type":"response.completed","response":{"status":"completed","output":output}});
        let none = || end(json!([]));
        let (early, last) = (Some("early"), Some("final"));
        let signed = |by: &str| json!({"type":"thinking","thinking":"","signature":format!("llmux-rs1:codex:{by}")});
        let summary = json!({"type":"thinking","thinking":"why"});
        let hi = json!({"type":"text","text":"hi"});
        for (events, content) in [
            (
                vec![added(early), done(last), text.clone(), none()],
                json!([signed("final"), hi]),
            ),
            (
                vec![added(None), done(last), text.clone(), none()],
                json!([signed("final"), hi]),
            ),
            (
                vec![done(last), text.clone(), none()],
                json!([signed("final"), hi]),
            ),
            // A later item started first: it waits for the reasoning.
            (
                vec![added(early), text.clone(), done(last), none()],
                json!([signed("final"), hi]),
            ),
            // Only the terminal output has the finished item.
            (
                vec![added(early), text.clone(), end(json!([item(last)]))],
                json!([signed("final"), hi]),
            ),
            // A repeated close changes nothing.
            (
                vec![
                    added(early),
                    done(last),
                    done(early),
                    text.clone(),
                    end(json!([item(early)])),
                ],
                json!([signed("final"), hi]),
            ),
            // Summary text is not held back, so it comes before the signature,
            // also when one part ends before the next one starts.
            (
                vec![added(early), why.clone(), done(last), text.clone(), none()],
                json!([summary, signed("final"), hi]),
            ),
            (
                vec![
                    added(early),
                    why.clone(),
                    why_done,
                    so.clone(),
                    done(last),
                    text.clone(),
                    none(),
                ],
                json!([summary, {"type":"thinking","thinking":"so"}, signed("final"), hi]),
            ),
            // Only one copy came.
            (
                vec![added(early), done(None), text.clone(), none()],
                json!([signed("early"), hi]),
            ),
            (
                vec![added(early), text.clone(), none()],
                json!([signed("early"), hi]),
            ),
            (
                vec![added(None), done(None), text.clone(), none()],
                json!([hi]),
            ),
        ] {
            let (c, out) = run_with(
                ResponsesSseConverter::new().with_reasoning_replay(Some(ResponsesFlavor::Codex)),
                &events,
            );
            // The stream says the same as the whole answer, block by block: each is
            // open from its start to its one stop, and no other one meanwhile.
            let (mut streamed, mut open) = (Vec::<Value>::new(), None);
            for (_, v) in &out {
                let index = v["index"].as_u64();
                match v["type"].as_str().unwrap_or_default() {
                    "content_block_start" => {
                        assert_eq!(index, Some(streamed.len() as u64), "{events:?}");
                        assert_eq!(open.replace(index), None, "{events:?}");
                        let mut block = v["content_block"].clone();
                        if block["signature"] == "" {
                            block.as_object_mut().unwrap().remove("signature");
                        }
                        streamed.push(block);
                    }
                    "content_block_stop" => assert_eq!(open.take(), Some(index)),
                    "content_block_delta" => {
                        assert_eq!(open, Some(index), "{events:?}");
                        let block = &mut streamed[index.unwrap() as usize];
                        for key in ["text", "thinking"] {
                            if let Some(more) = v["delta"][key].as_str() {
                                block[key] =
                                    json!(format!("{}{more}", block[key].as_str().unwrap()));
                            }
                        }
                        if v["delta"]["type"] == "signature_delta" {
                            assert!(
                                block.get("signature").is_none(),
                                "one signature: {events:?}"
                            );
                            block["signature"] = v["delta"]["signature"].clone();
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(open, None, "{events:?}");
            assert_eq!(json!(streamed), content, "{events:?}");
            assert_eq!(
                c.into_message_json().unwrap()["content"],
                content,
                "{events:?}"
            );
        }
        // A stream that breaks off fails the turn, whatever waits behind the
        // open item: nothing is cut short without an error.
        let mut c =
            ResponsesSseConverter::new().with_reasoning_replay(Some(ResponsesFlavor::Codex));
        for event in [added(early), text] {
            c.on_event(&format!("data: {event}"));
        }
        let end = String::from_utf8(c.on_end()).unwrap();
        assert!(end.contains("event: error"), "{end}");
        assert!(c.into_message_json().is_none());
        // The summary reaches the client while the item is still open.
        let mut c =
            ResponsesSseConverter::new().with_reasoning_replay(Some(ResponsesFlavor::Codex));
        c.on_event(&format!("data: {}", added(early)));
        for part in [why, so] {
            let live = String::from_utf8(c.on_event(&format!("data: {part}"))).unwrap();
            assert!(live.contains("thinking_delta"), "{live}");
            let mut end = part;
            end["type"] = json!("response.reasoning_summary_part.done");
            end["part"] = json!({"type":"summary_text","text":end["delta"]});
            c.on_event(&format!("data: {end}"));
        }
    }

    #[test]
    fn ownership_unrelated_terminal_item_cannot_inherit_an_unfinished_call() {
        let open = json!({"type":"response.output_item.added",
            "item":{"type":"function_call","name":"Read","call_id":"unfinished"}});
        for end in terminal_batches(json!([{"type":"function_call","id":"other",
            "status":"completed","arguments":r#"{"file_path":"other"}"#}]))
        {
            assert_rejected_before_delivery(&[open.clone(), end]);
        }
    }

    #[test]
    fn ownership_compact_array_cannot_bridge_a_pending_index() {
        let mut f = two_tool_calls();
        f[1].as_object_mut().unwrap().remove("output_index");
        for end in terminal_batches(
            json!([{"type":"function_call","id":"fc_1","call_id":"c1","status":"completed"}]),
        ) {
            assert_rejected_before_delivery(&[
                json!({"type":"response.output_item.added","item":{"type":"reasoning","id":"r"}}),
                f[1].clone(),
                json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":f[2]["delta"]}),
                end,
            ]);
        }
    }

    #[test]
    fn ownership_partial_parallel_batch_needs_evidence_for_new_arguments() {
        let mut f = two_tool_calls();
        f[1]["item"]["name"] = json!("Read");
        let mut cap = incomplete_event(Some("max_output_tokens"));
        cap["response"]["output"] = json!([{"type":"function_call","call_id":"c2","name":"Read",
            "status":"completed","arguments":f[5]["delta"]}]);
        assert_rejected_before_delivery(&[f[1].clone(), f[4].clone(), cap.clone()]);

        // An item ID, an explicit index, or already linked argument bytes
        // corroborate the surviving call even with its sibling omitted.
        for evidence in ["id", "output_index", "delta"] {
            let mut frames = vec![f[1].clone(), f[4].clone()];
            let mut end = cap.clone();
            match evidence {
                "id" => end["response"]["output"][0]["id"] = json!("fc_2"),
                "output_index" => end["response"]["output"][0]["output_index"] = json!(1),
                _ => frames.push(f[5].clone()),
            }
            frames.push(end);
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(true, None),
                &frames,
            );
            assert_eq!(c.error_message(), None);
            assert_eq!(partial_json(&events, 0), f[5]["delta"]);
            assert_eq!(
                aggregate_tool_calls(&c.into_message_json().unwrap()),
                [("c2".into(), json!({"path":"/a"}))]
            );
        }
    }

    #[test]
    fn ownership_anonymous_terminal_can_only_repeat_complete_indexed_input() {
        let args = r#"{"file_path":"sample.txt"}"#;
        let bare = json!({"type":"function_call","arguments":args,"status":"completed"});
        for mut open in [
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"function_call","call_id":"c","name":"Read","arguments":""}}),
            two_tool_calls()[4].clone(),
        ] {
            open["output_index"] = json!(0);
            let mut indexed = bare.clone();
            indexed["output_index"] = json!(0);
            for end in terminal_batches(json!([bare])) {
                assert_rejected_before_delivery(&[open.clone(), end.clone()]);
                assert_rejected_before_delivery(&[
                    open.clone(),
                    json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{"}),
                    end.clone(),
                ]);
                let prior = json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":args});
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(true, None),
                    &[open.clone(), prior, end],
                );
                assert_eq!(c.error_message(), None);
                assert_eq!(partial_json(&events, 0), args);
                assert_eq!(
                    c.into_message_json().unwrap()["content"][0]["input"]["file_path"],
                    "sample.txt"
                );
            }
            for end in terminal_batches(json!([indexed])) {
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(true, None),
                    &[open.clone(), end],
                );
                assert_eq!(c.error_message(), None);
                assert_eq!(partial_json(&events, 0), args);
            }
        }
    }

    #[test]
    fn ownership_two_unidentified_completions_cannot_use_offsets_as_addresses() {
        let f = two_tool_calls();
        for end in terminal_batches(json!([
            {"type":"function_call","arguments":f[5]["delta"],"status":"completed"},
            {"type":"function_call","arguments":f[2]["delta"],"status":"completed"}
        ])) {
            assert_rejected_before_delivery(&[f[1].clone(), f[4].clone(), end]);
        }
    }

    #[test]
    fn compact_output_matches_queued_text_prefixes_not_array_offsets() {
        let message =
            |s: &str| json!({"type":"message","content":[{"type":"output_text","text":s}]});
        let mut first = message("ab");
        first["id"] = json!("x");
        first["output_index"] = json!(0);
        let mut y = message("c");
        y["id"] = json!("y");
        let mut z = message("d");
        z["id"] = json!("z");
        let start =
            |i, s| json!({"type":"response.output_item.added","output_index":i,"item":message(s)});
        let mut prefix = vec![
            json!({"type":"response.output_text.delta","output_index":0,"delta":"a"}),
            json!({"type":"response.output_text.delta","item_id":"x","delta":"b"}),
            start(1, "c"),
            start(2, "d"),
        ];
        for in_batch in [false, true] {
            let mut frames = prefix.clone();
            if !in_batch {
                frames.push(json!({"type":"response.output_item.done","item":first}));
            }
            for mut batch in [
                vec![y.clone(), z.clone()],
                vec![z.clone(), y.clone()],
                vec![y.clone()],
            ] {
                if in_batch {
                    batch.insert(0, first.clone());
                }
                for end in terminal_batches(json!(batch)) {
                    let mut turn = frames.clone();
                    turn.push(end);
                    let (c, wire) = run_with(
                        ResponsesSseConverter::new().with_client_delivery(true, None),
                        &turn,
                    );
                    assert_eq!(c.error_message(), None, "{turn:?}");
                    assert_closed_blocks(&wire);
                    assert_eq!(streamed_text(&wire), "abcd");
                    assert_eq!(
                        c.into_message_json().unwrap()["content"],
                        json!([
                            {"type":"text","text":"ab"},{"type":"text","text":"c"},{"type":"text","text":"d"}
                        ])
                    );
                }
            }
        }
        prefix[3] = start(2, "c");
        prefix.push(json!({"type":"response.output_item.done","item":first}));
        let tool = json!({"type":"function_call","call_id":"bad","name":"Read","status":"completed","arguments":"{}"});
        for end in terminal_batches(json!([tool, y])) {
            let mut invalid = prefix.clone();
            invalid.push(end);
            assert_rejected_before_delivery(&invalid);
        }
    }

    #[test]
    fn compact_output_uses_queued_suffixes_to_distinguish_shared_prefixes() {
        let mut frames = vec![
            json!({"type":"response.output_text.delta","output_index":0,"delta":"a"}),
            json!({"type":"response.output_text.delta","item_id":"x","delta":"b"}),
        ];
        let mut output = Vec::new();
        for (index, id, suffix) in [(1, "y", "c"), (2, "z", "d")] {
            frames.push(json!({"type":"response.output_item.added","output_index":index,"item":{"type":"message","content":[{"type":"output_text","text":"same-"}]}}));
            frames.push(
                json!({"type":"response.output_text.delta","output_index":index,"delta":suffix}),
            );
            output.push(json!({"type":"message","id":id,"content":[{"type":"output_text","text":format!("same-{suffix}")}]}));
        }
        frames.push(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"x","content":[{"type":"output_text","text":"ab"}]}}));
        output.reverse();
        for end in terminal_batches(json!(output)) {
            let mut turn = frames.clone();
            turn.push(end);
            let (c, wire) = run(&turn);
            assert_eq!(c.error_message(), None);
            assert_closed_blocks(&wire);
            assert_eq!(streamed_text(&wire), "absame-csame-d");
            let m = c.into_message_json().unwrap();
            assert_eq!(m["content"][1]["text"], "same-c");
            assert_eq!(m["content"][2]["text"], "same-d");
        }
    }

    #[test]
    fn compact_output_checks_each_part_of_deferred_closes() {
        let mut frames = vec![
            json!({"type":"response.output_text.delta","output_index":0,"delta":"a"}),
            json!({"type":"response.output_text.delta","item_id":"x","delta":"b"}),
        ];
        let mut output = Vec::new();
        for (index, id, text) in [(1, "y", "c"), (2, "z", "d")] {
            frames.push(json!({"type":"response.output_item.added","output_index":index,"item":{"type":"message","content":[]}}));
            let mut item = json!({"type":"message","content":[{"type":"output_text","text":"="},{"type":"output_text","text":text}]});
            frames
                .push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
            item["id"] = json!(id);
            output.push(item);
        }
        frames.push(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"x","content":[{"type":"output_text","text":"ab"}]}}));
        output.reverse();
        for end in terminal_batches(json!(output)) {
            let mut turn = frames.clone();
            turn.push(end);
            let (c, wire) = run(&turn);
            assert_eq!(c.error_message(), None);
            assert_eq!(streamed_text(&wire), "ab=c=d");
            let m = c.into_message_json().unwrap();
            assert_eq!(m["content"][2]["text"], "c");
            assert_eq!(m["content"][4]["text"], "d");
        }
    }

    #[test]
    fn empty_terminal_content_does_not_contradict_an_indexed_message() {
        for end in terminal_batches(json!([{"id":"x","type":"message","content":[]}])) {
            let (c, wire) = run(&[
                json!({"type":"response.output_text.delta","output_index":0,"delta":"abc"}),
                end,
            ]);
            assert_eq!(c.error_message(), None);
            assert_eq!(streamed_text(&wire), "abc");
            assert_eq!(c.into_message_json().unwrap()["content"][0]["text"], "abc");
        }
    }

    #[test]
    fn ownership_compact_text_can_match_a_unique_content_prefix() {
        let (c, events) = run(&[
            json!({"type":"response.output_text.delta","item_id":"a","delta":"one"}),
            json!({"type":"response.output_item.done","item":{"type":"message","id":"a"}}),
            json!({"type":"response.output_text.delta","item_id":"b","delta":"tw"}),
            json!({"type":"response.completed","response":{"output":[{"type":"message",
                "content":[{"type":"output_text","text":"two"}]}]}}),
        ]);
        assert_eq!(c.error_message(), None);
        assert_eq!(streamed_text(&events), "onetwo");
        assert_eq!(
            c.into_message_json().unwrap()["content"],
            json!([{"type":"text","text":"one"},{"type":"text","text":"two"}])
        );
    }

    #[test]
    fn confirmed_tool_closes_on_the_validated_argument_bridge_before_text() {
        let mut f = two_tool_calls();
        f[4].as_object_mut().unwrap().remove("output_index");
        let args = json!({"type":"response.function_call_arguments.done",
            "output_index":1,"arguments":f[5]["delta"]});
        let mut bridge = args.clone();
        bridge["item_id"] = json!("fc_2");
        let mut frames = [
            f[4].clone(),
            args,
            json!({"type":"response.output_item.done","item":{"id":"fc_2","status":"completed"}}),
            bridge,
            json!({"type":"response.output_text.delta","item_id":"m","delta":"after"}),
            f[7].clone(),
        ];
        let mut repeat = frames[0].clone();
        repeat["output_index"] = json!(1);
        for link in [&frames[3], &repeat] {
            let mut c = ResponsesSseConverter::new().with_client_delivery(true, None);
            for frame in &frames[..3] {
                let bytes = String::from_utf8(c.on_event(&event(frame))).unwrap();
                assert!(!bytes.contains("content_block_start"));
            }
            let early = String::from_utf8(c.on_event(&event(link))).unwrap();
            assert!(
                early.contains("tool_use") && early.contains("content_block_stop"),
                "{link}: {early:?}"
            );
            let (c, rest) = run_with(c, &frames[4..]);
            assert!(streamed_tool_calls(&rest).is_empty());
            assert_eq!(streamed_text(&rest), "after");
            assert_eq!(
                aggregate_tool_calls(&c.into_message_json().unwrap()),
                [("c2".into(), json!({"path":"/a"}))]
            );
        }
        // A retry before the bridge must respect the queued close as well.
        let mut pending = frames.to_vec();
        let mut retry = frames[0].clone();
        retry["item"]["status"] = json!("in_progress");
        pending.insert(3, retry);
        assert_rejected_before_delivery(&pending);

        frames[3]["arguments"] = json!("{}");
        assert_rejected_before_delivery(&frames);
        repeat["item"]["status"] = json!("failed");
        frames[3] = repeat;
        assert_rejected_before_delivery(&frames);
    }

    #[test]
    fn ownership_joint_argument_address_can_bridge_two_sparse_prefixes() {
        let mut f = two_tool_calls();
        f[1].as_object_mut().unwrap().remove("output_index");
        f[1]["item"].as_object_mut().unwrap().remove("id");
        let mut frames = vec![
            f[1].clone(),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{"}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":r#""command":"#}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":0,"arguments":f[2]["delta"]}),
            json!({"type":"response.output_item.done","item":{"call_id":"c1","id":"fc_1","status":"completed"}}),
            f[7].clone(),
        ];
        let (c, events) = run(&frames);
        assert_eq!(c.error_message(), None);
        assert_eq!(partial_json(&events, 0), f[2]["delta"]);
        frames[4]["output_index"] = json!(1);
        assert_rejected_before_delivery(&frames);
    }

    #[test]
    fn ownership_untyped_terminal_requires_a_real_owner() {
        for end in
            terminal_batches(json!([{"id":"unrelated","arguments":"{}","status":"completed"}]))
        {
            let (c, events) = run(&[
                json!({"type":"response.output_text.delta","delta":"not a tool"}),
                end,
            ]);
            assert_eq!(types(&events).last(), Some(&"error"));
            assert!(c.into_message_json().is_none());
        }
    }

    #[test]
    fn ownership_full_layout_preserves_parallel_pending_input_and_hidden_slots() {
        let mut f = two_tool_calls();
        f[1].as_object_mut().unwrap().remove("output_index");
        f[4].as_object_mut().unwrap().remove("output_index");
        let hidden = json!({"id":"x","type":"web_search_call"});
        let output = json!([hidden, {"id":"fc_1","status":"completed"}, {"call_id":"c2","status":"completed"}]);
        for end in terminal_batches(output) {
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(true, None),
                &[
                    json!({"type":"response.output_item.added","output_index":0,"item":hidden}),
                    f[1].clone(),
                    f[4].clone(),
                    json!({"type":"response.function_call_arguments.done","output_index":2,"arguments":f[5]["delta"]}),
                    json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":f[2]["delta"]}),
                    end,
                ],
            );
            assert_eq!(c.error_message(), None);
            assert_eq!(partial_json(&events, 0), f[2]["delta"]);
            assert_eq!(partial_json(&events, 1), f[5]["delta"]);
            assert_eq!(
                aggregate_tool_calls(&c.into_message_json().unwrap()).len(),
                2
            );
        }
    }

    #[test]
    fn ownership_terminal_explicit_index_must_agree_even_when_ids_match() {
        let f = two_tool_calls();
        let mut a = f[3]["item"].clone();
        a["output_index"] = json!(1);
        a["status"] = json!("completed");
        for end in terminal_batches(json!([a, f[6]["item"]])) {
            assert_rejected_before_delivery(&[f[1].clone(), f[4].clone(), end]);
        }
    }

    #[test]
    fn sparse_tool_unlinked_snapshot_needs_a_later_address_bridge() {
        let f = two_tool_calls();
        for by_index in [false, true] {
            let mut start = f[1].clone();
            let mut args =
                json!({"type":"response.function_call_arguments.done", "arguments":f[2]["delta"]});
            if by_index {
                start.as_object_mut().unwrap().remove("output_index");
                args["output_index"] = json!(0);
            } else {
                start["item"].as_object_mut().unwrap().remove("id");
                args["item_id"] = json!("fc_1");
            }
            for at_terminal in [true, false] {
                let mut frames = vec![start.clone(), args.clone(), args.clone()];
                let done =
                    json!({"type":"function_call","id":"fc_1","call_id":"c1","status":"completed"});
                if at_terminal {
                    frames.push(json!({"type":"response.completed","response":{"output":[done]}}));
                } else {
                    frames.push(
                        json!({"type":"response.output_item.done","output_index":0,"item":done}),
                    );
                    frames.push(f[7].clone());
                }
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(true, None),
                    &frames,
                );
                assert_eq!(c.error_message(), None);
                assert_eq!(partial_json(&events, 0), f[2]["delta"]);
                assert_eq!(
                    aggregate_tool_calls(&c.into_message_json().unwrap()),
                    [("c1".into(), json!({"command":"ls"}))]
                );
            }
            for change in ["arguments", "name", "address"] {
                let mut bad = args.clone();
                match change {
                    "arguments" => bad["arguments"] = json!("{}"),
                    "name" => bad["name"] = json!("Read"),
                    _ if by_index => bad["output_index"] = json!(1),
                    _ => bad["item_id"] = json!("wrong"),
                }
                let mut close = f[3].clone();
                close["item"]["status"] = json!("completed");
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(true, None),
                    &[start.clone(), bad, close, f[7].clone()],
                );
                assert!(streamed_tool_calls(&events).is_empty());
                assert_eq!(types(&events).last(), Some(&"error"));
                assert!(c.into_message_json().is_none());
            }
        }
    }

    #[test]
    fn sparse_tool_repeated_announcement_is_not_an_argument_delta() {
        let f = two_tool_calls();
        for prefix in ["", "{\"command\":", f[2]["delta"].as_str().unwrap()] {
            let mut open = f[1].clone();
            open["item"]["arguments"] = json!(prefix);
            let mut delta = f[2].clone();
            delta["delta"] = json!(&f[2]["delta"].as_str().unwrap()[prefix.len()..]);
            let (c, events) = run(&[
                open.clone(),
                delta.clone(),
                open.clone(),
                f[3].clone(),
                f[7].clone(),
            ]);
            assert_eq!(c.error_message(), None);
            assert_eq!(partial_json(&events, 0), f[2]["delta"]);
            assert_eq!(streamed_tool_calls(&events).len(), 1);
            let mut changed = open.clone();
            changed["item"]["arguments"] = json!("{");
            let (c, _) = run(&[open, delta, changed, f[7].clone()]);
            assert!(c.into_message_json().is_none());
        }
    }

    #[test]
    fn sparse_tool_terminal_with_two_anonymous_owners_cannot_guess_by_position() {
        let f = two_tool_calls();
        let opens = ["c1", "c2"].map(|call| json!({"type":"response.output_item.added", "item":{"type":"function_call","name":"Read","call_id":call}}));
        for mut end in [f[7].clone(), incomplete_event(Some("max_output_tokens"))] {
            end["response"]["output"] = json!([
                {"type":"function_call","status":"completed","arguments":r#"{"file_path":"b"}"#},
                {"type":"function_call","status":"completed","arguments":r#"{"file_path":"a"}"#},
            ]);
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(true, None),
                &[opens[0].clone(), opens[1].clone(), end],
            );
            assert!(streamed_tool_calls(&events).is_empty());
            assert_eq!(types(&events).last(), Some(&"error"));
            assert!(c.into_message_json().is_none());
        }
    }

    #[test]
    fn sparse_tool_parallel_closes_use_call_ids_even_before_delivery() {
        let f = two_tool_calls();
        let mut frames = vec![f[1].clone(), f[4].clone()];
        for (call, args) in [("c2", &f[5]["delta"]), ("c1", &f[2]["delta"])] {
            frames.push(json!({"type":"response.function_call_arguments.done",
                "call_id":call,"arguments":args}));
            frames.push(json!({"type":"response.output_item.done","item":{
                "type":"function_call","call_id":call,"status":"completed"}}));
        }
        frames.push(f[7].clone());
        for hold in [true, false] {
            let (c, events) = run_with(
                ResponsesSseConverter::new().with_client_delivery(hold, None),
                &frames,
            );
            assert_eq!(c.error_message(), None);
            assert_eq!(
                streamed_tool_calls(&events),
                [("c1".into(), "Bash".into()), ("c2".into(), "Read".into())]
            );
            assert_eq!(partial_json(&events, 0), f[2]["delta"]);
            assert_eq!(partial_json(&events, 1), f[5]["delta"]);
            assert_eq!(
                aggregate_tool_calls(&c.into_message_json().unwrap()),
                [
                    ("c1".into(), json!({"command":"ls"})),
                    ("c2".into(), json!({"path":"/a"})),
                ]
            );
        }
    }

    #[test]
    fn sparse_tool_call_binds_late_addresses_on_arguments_or_terminal() {
        let f = two_tool_calls();
        for (open, args, close) in [
            (
                json!({"item":f[1]["item"]}),
                json!({"output_index":0,"call_id":"c1"}),
                json!({"output_index":0,"item":{"status":"completed"}}),
            ),
            (
                json!({"output_index":0,"item":{"type":"function_call","name":"Bash","call_id":"c1"}}),
                json!({"call_id":"c1","item_id":"fc_1"}),
                json!({"item":{"id":"fc_1","status":"completed"}}),
            ),
            (
                json!({"item":f[1]["item"]}),
                json!({"item_id":"fc_1"}),
                Value::Null,
            ),
        ] {
            for mut terminal in [f[7].clone(), incomplete_event(Some("max_output_tokens"))] {
                let mut frames = vec![open.clone(), args.clone()];
                frames[0]["type"] = json!("response.output_item.added");
                frames[1]["type"] = json!("response.function_call_arguments.done");
                frames[1]["arguments"] = f[2]["delta"].clone();
                if !close.is_null() {
                    let mut done = close.clone();
                    done["type"] = json!("response.output_item.done");
                    frames.push(done);
                }
                terminal["response"]["output"] = json!([{"call_id":"c1","status":"completed"}]);
                frames.push(terminal);
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(true, None),
                    &frames,
                );
                assert_eq!(c.error_message(), None, "{frames:?}");
                assert_eq!(streamed_tool_calls(&events), [("c1".into(), "Bash".into())]);
                assert_eq!(partial_json(&events, 0), f[2]["delta"]);
                assert_eq!(
                    aggregate_tool_calls(&c.into_message_json().unwrap()),
                    [("c1".into(), json!({"command":"ls"}))]
                );
            }
        }
    }

    // Verify what the proxy actually books, even when conversion rejects
    // the response. The cache-read subset must not count as fresh input.
    fn booked_usage(converter: &ResponsesSseConverter) -> (u64, Option<u64>, u64) {
        let totals = crate::proxy::server::UsageTotals::default();
        let account = crate::scheduler::AccountId("fixture".into());
        let usage = converter.usage();
        totals.record_usage(&account, &usage);
        let booked = totals.get(&account);
        (
            booked.input_tokens,
            usage.cache_read_input_tokens,
            booked.output_tokens,
        )
    }

    #[test]
    fn sparse_tool_legacy_terminal_validates_every_id_before_releasing_calls() {
        let f = two_tool_calls();
        for terminal in [f[7].clone(), incomplete_event(Some("max_output_tokens"))] {
            for second_id in [json!("fc_2"), json!("fc_1"), json!(""), Value::Null] {
                let mut terminal = terminal.clone();
                terminal["response"]["output"] = json!([
                    {"type":"function_call","id":"fc_1","call_id":"c1","status":"completed","arguments":f[2]["delta"]},
                    {"type":"function_call","id":second_id,"call_id":"c2","status":"completed","arguments":f[5]["delta"]},
                ]);
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(true, None),
                    &[
                        json!({"type":"response.output_item.added","item":{"type":"function_call","name":"Bash","call_id":"c1"}}),
                        json!({"type":"response.output_item.added","item":{"type":"function_call","name":"Read","call_id":"c2"}}),
                        terminal,
                    ],
                );
                assert_eq!(booked_usage(&c), (56, Some(64), 302));
                if second_id == "fc_2" {
                    assert_eq!(partial_json(&events, 0), f[2]["delta"]);
                    assert_eq!(partial_json(&events, 1), f[5]["delta"]);
                    assert_eq!(
                        aggregate_tool_calls(&c.into_message_json().unwrap()).len(),
                        2
                    );
                } else {
                    assert!(streamed_tool_calls(&events).is_empty());
                    assert_eq!(types(&events).last(), Some(&"error"));
                    assert!(c.into_message_json().is_none());
                }
            }
        }
    }

    #[test]
    fn sparse_tool_conflicting_and_ambiguous_completions_never_claim_the_wire() {
        let f = two_tool_calls();
        for bad in [
            json!({"type":"response.output_item.done","item":{"type":"function_call","status":"completed","arguments":"{}"}}),
            json!({"type":"response.output_item.done","item":{"id":"fc_1","call_id":"c2","status":"completed","arguments":"{}"}}),
            json!({"type":"response.output_item.done","call_id":"c1","item":{"id":"fc_2","call_id":"c2","status":"completed","arguments":"{}"}}),
            json!({"type":"response.function_call_arguments.done","call_id":"c1","output_index":1,"arguments":"{}"}),
            json!({"type":"response.function_call_arguments.done","call_id":"c1","item_id":"changed","arguments":"{}"}),
        ] {
            for hold in [true, false] {
                let (c, events) = run_with(
                    ResponsesSseConverter::new().with_client_delivery(hold, None),
                    &[f[1].clone(), f[4].clone(), bad.clone()],
                );
                assert_eq!(types(&events).last(), Some(&"error"), "{bad}");
                assert!(!types(&events).contains(&"content_block_stop"));
                assert!(partial_json(&events, 0).is_empty());
                assert!(c.into_message_json().is_none());
            }
        }
    }

    #[test]
    fn review_parallel_calls_reject_unaddressed_argument_data() {
        let frames = two_tool_calls();
        for data in [
            json!({"type":"response.function_call_arguments.done","arguments":"{}"}),
            json!({"type":"response.function_call_arguments.delta","delta":"{}"}),
        ] {
            let (c, events) = run(&[frames[1].clone(), frames[4].clone(), data]);
            assert_eq!(c.error_message(), Some("ambiguous tool arguments"));
            assert!(partial_json(&events, 0).is_empty());
            assert!(!types(&events).contains(&"content_block_stop"));
        }
    }

    #[test]
    fn review_cap_rejects_item_and_call_ids_pointing_to_different_tools() {
        let mut frames = two_tool_calls();
        let mut cap = incomplete_event(Some("max_output_tokens"));
        cap["response"]["output"] = json!([
            {"type":"function_call","id":"fc_1","call_id":"c1","status":"incomplete"},
            {"type":"function_call","id":"fc_2","call_id":"c1","status":"incomplete"}]);
        *frames.last_mut().unwrap() = cap;
        let (c, events) = run(&frames);
        assert_eq!(types(&events).last(), Some(&"error"));
        assert!(!types(&events).contains(&"content_block_stop"));
        assert!(c.into_message_json().is_none());
    }

    #[test]
    fn review_cap_needs_positive_confirmation_of_a_provisional_tool() {
        let frames = completed_with_tool_args(r#"{"x":1}"#);
        for confirmed in [false, true] {
            let mut cap = incomplete_event(Some("max_output_tokens"));
            if confirmed {
                let mut call = frames[3]["item"].clone();
                call["status"] = json!("completed");
                cap["response"]["output"] = json!([call]);
            } else {
                cap["response"].as_object_mut().unwrap().remove("output");
            }
            let (c, events) = run(&[
                frames[1].clone(),
                json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"x\":"}),
                json!({"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":frames[2]["delta"]}),
                json!({"type":"response.output_item.done","item":{"id":"fc_1","type":"function_call"}}),
                cap,
            ]);
            let message = c.into_message_json().unwrap();
            assert_eq!(message["stop_reason"], "max_tokens");
            assert_eq!(
                serde_json::from_str::<Value>(&partial_json(&events, 0)).is_ok(),
                confirmed
            );
            assert_eq!(aggregate_tool_calls(&message).len(), usize::from(confirmed));
        }
    }

    #[test]
    fn terminal_recovery_releases_no_calls_when_a_later_item_is_invalid() {
        let frames = completed_with_tool_args(r#"{"x":1}"#);
        let mut first = frames[3]["item"].clone();
        first["status"] = json!("completed");
        for mut terminal in [
            frames[4].clone(),
            incomplete_event(Some("max_output_tokens")),
        ] {
            for bad in [Value::Null, json!("[]"), json!("{")] {
                terminal["response"]["output"] = json!([first,
                    {"type":"function_call","id":"fc_2","name":"Read","call_id":"c2",
                     "status":"completed","arguments":bad}]);
                let (c, events) = run(&[frames[1].clone(), terminal.clone()]);
                assert_eq!(
                    types(&events),
                    ["message_start", "content_block_start", "error"],
                    "{terminal}"
                );
                assert_eq!(booked_usage(&c), (56, Some(64), 302));
                assert!(c.into_message_json().is_none());
            }
        }
    }

    #[test]
    fn completion_rejected_tool_still_meters_the_first_terminal_once() {
        let frames = completed_with_tool_args(r#"{"x":1}"#);
        for kind in [
            "response.completed",
            "response.incomplete",
            "response.failed",
        ] {
            let (converter, events) = run(&[
                frames[1].clone(),
                json!({"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":null}),
                json!({"type":"response.output_text.delta","delta":"must not escape"}),
                json!({"type":kind,"response":{"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":40},"output_tokens":20}}}),
                json!({"type":"response.completed","response":{"usage":{"input_tokens":999,"output_tokens":999}}}),
            ]);
            assert_eq!(
                types(&events),
                ["message_start", "content_block_start", "error"]
            );
            assert_eq!(booked_usage(&converter), (60, Some(40), 20));
            assert!(converter.into_message_json().is_none());
        }
    }

    #[test]
    fn completion_invalid_or_conflicting_snapshots_fail_closed() {
        let frames = completed_with_tool_args(r#"{"x":1}"#);
        for bad in [
            json!({"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":null}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{"}),
            json!({"type":"response.function_call_arguments.done","item_id":"other","arguments":"{}"}),
            json!({"type":"response.output_item.done","item":{"id":"fc_1","arguments":[]}}),
            json!({"type":"response.output_item.done","item":{"type":"function_call","id":"new","arguments":"{}"}}),
        ] {
            let (converter, events) = run(&[frames[1].clone(), bad.clone(), frames[4].clone()]);
            assert_eq!(types(&events).last(), Some(&"error"), "{bad}");
            assert!(!types(&events).contains(&"message_stop"));
            assert!(converter.into_message_json().is_none());
        }
        let mut conflict = frames;
        conflict[3]["item"]["arguments"] = json!(r#"{"x":2}"#);
        let (converter, events) = run(&conflict);
        assert_eq!(types(&events).last(), Some(&"error"));
        assert!(converter.into_message_json().is_none());
    }

    #[test]
    fn a_buffered_argumentless_tool_call_still_reaches_the_stream() {
        // Two parallel calls: the first streams JSON and holds the wire, so
        // the second is buffered — and the second has NO arguments at all, so
        // it has zero bytes to flush. A "pending = has un-emitted bytes"
        // predicate skips it forever: it never reaches the wire while the
        // aggregate still lists it, telling the non-streaming client about a
        // call the streaming client never saw. The second also finishes FIRST,
        // so nothing about arrival order can rescue it.
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": "{\"x\":1}"}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "now", "arguments": ""}}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "now", "arguments": ""}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": "{\"x\":1}"}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed",
                                "incomplete_details": null, "usage": usage_fixture()}}),
        ]);
        assert_eq!(
            streamed_tool_calls(&events),
            vec![
                ("c1".to_string(), "Bash".to_string()),
                ("c2".to_string(), "now".to_string()),
            ],
            "both calls are announced on the wire, once each, in item order"
        );
        let starts = events
            .iter()
            .filter(|(t, _)| t == "content_block_start")
            .count();
        let stops = events
            .iter()
            .filter(|(t, _)| t == "content_block_stop")
            .count();
        assert_eq!(starts, 2, "no duplicate blocks: {events:?}");
        assert_eq!(stops, starts, "every opened block closes exactly once");

        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(
            aggregate_tool_calls(&message),
            vec![
                ("c1".to_string(), json!({"x": 1})),
                ("c2".to_string(), json!({})),
            ],
            "and the aggregate lists exactly the calls the stream announced"
        );
        assert_eq!(message["stop_reason"], "tool_use");
    }

    #[test]
    fn a_buffered_tool_call_interrupted_by_the_cap_is_inert_on_the_stream() {
        // Same buffering, but the cap fires before either call finishes. The
        // buffered call reaches the wire only via the terminal flush, so its
        // truncation marker must already be in its buffer — otherwise it is
        // emitted as a pristine, runnable `input: {}`.
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": "{\"command\":\"rm -rf /tm"}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "Write", "arguments": ""}}),
            incomplete_event(Some("max_output_tokens")),
        ]);
        let streamed = streamed_tool_calls(&events);
        assert_eq!(
            streamed.len(),
            2,
            "both calls reach the wire, so BOTH need a marker — the buffered \
             one arrives only via the terminal flush: {events:?}"
        );
        for (index, id) in streamed
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (i as u64, id.clone()))
        {
            let accumulated = partial_json(&events, index);
            assert!(
                serde_json::from_str::<Value>(&accumulated).is_err(),
                "interrupted call {id} must not accumulate into anything runnable, \
                 got {accumulated:?}"
            );
        }
        assert_eq!(
            find(&events, "message_delta")["delta"]["stop_reason"],
            "max_tokens"
        );
        let message = converter.into_message_json().expect("aggregate");
        assert!(
            aggregate_tool_calls(&message).is_empty(),
            "neither interrupted call is runnable, so neither is aggregated: {message:?}"
        );
    }

    #[test]
    fn interleaved_text_is_relayed_verbatim_and_whole() {
        let (converter, events) = run(&interleaved_stream());
        assert_eq!(
            streamed_text(&events),
            "I will check <tag> it.",
            "text buffered behind a live tool call is flushed, byte for byte — \
             no loss, no reordering within the item, no scrub of <tag>"
        );
        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(
            message["content"][0]["type"], "text",
            "items keep upstream order in the aggregate"
        );
        assert_eq!(message["content"][0]["text"], "I will check <tag> it.");
    }

    #[test]
    fn anthropic_block_indexes_stay_dense_and_each_block_closes_once() {
        let (_, events) = run(&interleaved_stream());
        assert_closed_blocks(&events);
    }

    fn assert_closed_blocks(events: &[(String, Value)]) {
        assert_eq!(types(events).last(), Some(&"message_stop"));
        let mut open: Vec<u64> = Vec::new();
        let mut expected_next = 0u64;
        for (kind, value) in events {
            match kind.as_str() {
                "content_block_start" => {
                    let index = value["index"].as_u64().expect("index");
                    assert_eq!(index, expected_next, "indexes must be dense: {events:?}");
                    expected_next += 1;
                    assert!(open.is_empty(), "only one block may be open: {events:?}");
                    open.push(index);
                }
                "content_block_delta" => {
                    let index = value["index"].as_u64().expect("index");
                    assert_eq!(
                        open.first(),
                        Some(&index),
                        "a delta may only target the open block: {events:?}"
                    );
                }
                "content_block_stop" => {
                    let index = value["index"].as_u64().expect("index");
                    assert_eq!(open.pop(), Some(index), "stop must match the open block");
                }
                "message_delta" => assert!(
                    open.is_empty(),
                    "every block closes before the terminal tail: {events:?}"
                ),
                _ => {}
            }
        }
        assert!(open.is_empty(), "a block was left open: {events:?}");
    }

    #[test]
    fn out_of_order_item_done_closes_the_right_block() {
        // `output_item.done` for the TEXT item arrives while the TOOL item is
        // the live block. Closing "whatever is open" would truncate the tool.
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "delta": "a"}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "save", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 1, "delta": "{\"x\":"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "role": "assistant"}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 1, "delta": "1}"}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "save", "arguments": "{\"x\":1}"}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed", "usage": usage_fixture()}}),
        ]);
        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(
            message["content"][1]["input"]["x"], 1,
            "a done for a different item must not close the live tool block"
        );
        assert_eq!(message["content"][0]["text"], "a");
        assert_eq!(
            events
                .iter()
                .filter(|(t, _)| t == "content_block_start")
                .count(),
            2,
            "two upstream items, two blocks — no stray empty block: {events:?}"
        );
    }

    #[test]
    fn two_concurrent_tool_items_do_not_merge_arguments() {
        let (converter, _) = run(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": "{\"command\":"}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "Read", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_2",
                   "output_index": 1, "delta": "{\"path\":\"/a\"}"}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": "\"ls\"}"}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "Read", "arguments": "{\"path\":\"/a\"}"}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": "{\"command\":\"ls\"}"}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed", "usage": usage_fixture()}}),
        ]);
        let message = converter.into_message_json().expect("aggregate");
        let content = message["content"].as_array().expect("content");
        assert_eq!(content.len(), 2, "two calls, two blocks: {content:?}");
        assert_eq!(content[0]["name"], "Bash");
        assert_eq!(
            content[0]["input"]["command"], "ls",
            "each call owns its own argument buffer"
        );
        assert_eq!(content[1]["name"], "Read");
        assert_eq!(content[1]["input"]["path"], "/a");
    }

    #[test]
    fn legacy_events_without_item_identity_keep_single_block_behavior() {
        // Pre-`output_index` captures (and every existing codex test) carry no
        // item identity at all. Identity routing must degrade to exactly the
        // old single-active-block behavior for them.
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "checking"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "function_call", "call_id": "call_9",
                            "name": "get_weather", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "delta": "{\"city\":"}),
            json!({"type": "response.function_call_arguments.delta", "delta": "\"Seoul\"}"}),
            json!({"type": "response.output_item.done",
                   "item": {"type": "function_call", "call_id": "call_9",
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Seoul\"}"}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed", "usage": usage_fixture()}}),
        ]);
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[4].1["index"], 1, "indexes sequence 0, 1");
        assert_eq!(events[5].1["delta"]["partial_json"], "{\"city\":");
        assert_eq!(events[6].1["delta"]["partial_json"], "\"Seoul\"}");
        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(message["content"][1]["input"]["city"], "Seoul");
    }

    // ---- §3b: tool arguments that are not an executable object ----

    /// A normal (uncapped) turn whose single function_call accumulates
    /// `args` — the shape that must be refused rather than silently dropped.
    fn completed_with_tool_args(args: &str) -> Vec<Value> {
        vec![
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": args}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": args}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed",
                                "incomplete_details": null, "usage": usage_fixture()}}),
        ]
    }

    /// Assert that a normal completion carrying `args` fails the whole
    /// response instead of quietly shipping a tool-less `tool_use` turn.
    fn assert_protocol_error(args: &str) {
        let (converter, events) = run(&completed_with_tool_args(args));
        assert_eq!(
            types(&events).last(),
            Some(&"error"),
            "a completed turn whose tool arguments are not an object is a \
             protocol violation, not a clean end: args={args:?} {events:?}"
        );
        assert!(
            !types(&events).contains(&"message_stop"),
            "a violated response must not also look finished: args={args:?}"
        );
        let message = converter
            .error_message()
            .expect("error message")
            .to_string();
        assert!(
            message.contains("Bash"),
            "the error must name the offending tool: {message:?}"
        );
        assert!(
            converter.into_message_json().is_none(),
            "aggregate must be a 502, not a 200 with the tool silently missing"
        );
    }

    #[test]
    fn malformed_tool_arguments_on_normal_completion_are_a_protocol_error() {
        // Nothing truncated this turn — the upstream called it complete — so
        // dropping the block would ship a `stop_reason: tool_use` turn with
        // no tool in it: a lie about a finished response.
        assert_protocol_error("{\"command\":\"ls");
    }

    #[test]
    fn scalar_tool_arguments_on_normal_completion_are_a_protocol_error() {
        // Valid JSON, but an Anthropic `tool_use.input` must be an OBJECT.
        assert_protocol_error("42");
    }

    #[test]
    fn array_tool_arguments_on_normal_completion_are_a_protocol_error() {
        assert_protocol_error("[1,2]");
    }

    #[test]
    fn interrupted_toolless_arguments_are_not_executable_on_the_stream() {
        // The cap fires after the tool item opened but before ANY argument
        // delta. A client accumulating zero partial_json would materialize
        // `{}` and run it, so the converter must leave the accumulation
        // unparseable — on the stream as well as in the aggregate.
        let (converter, events) = run(&[
            json!({"type": "response.created", "response": {"id": "resp_cut"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "delta": "let me run"}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": ""}}),
            incomplete_event(Some("max_output_tokens")),
        ]);
        let tool_index = events
            .iter()
            .find(|(t, v)| t == "content_block_start" && v["content_block"]["type"] == "tool_use")
            .and_then(|(_, v)| v["index"].as_u64())
            .expect("the tool block was already announced on the wire");
        let accumulated = partial_json(&events, tool_index);
        assert!(
            serde_json::from_str::<Value>(&accumulated).is_err(),
            "an interrupted tool's accumulated arguments must not parse into \
             anything runnable, got {accumulated:?}"
        );
        assert_eq!(
            find(&events, "message_delta")["delta"]["stop_reason"],
            "max_tokens",
            "the cap is still reported honestly"
        );
        let message = converter.into_message_json().expect("aggregate");
        let content = message["content"].as_array().expect("content");
        assert!(
            !content.iter().any(|b| b["type"] == "tool_use"),
            "and the aggregate drops it rather than shipping `{{}}`: {content:?}"
        );
        assert_eq!(
            content[0]["text"], "let me run",
            "partial text is preserved"
        );
    }

    // ---- Claude Code auto-mode safeguards (`safeguard_results`) ----

    /// Same as [`run`], but with the converter told the client requested
    /// server-side tool-use review.
    fn run_with_safeguards(events: &[Value]) -> (ResponsesSseConverter, Vec<(String, Value)>) {
        let mut converter = ResponsesSseConverter::new().with_safeguards_requested(true);
        let mut emitted = Vec::new();
        for e in events {
            emitted.extend_from_slice(&converter.on_event(&event(e)));
        }
        emitted.extend_from_slice(&converter.on_end());
        let text = String::from_utf8(emitted).expect("utf8");
        let parsed = text
            .split("\n\n")
            .filter(|c| !c.trim().is_empty())
            .map(|chunk| {
                let mut event_type = String::new();
                let mut data = String::new();
                for line in chunk.lines() {
                    if let Some(t) = line.strip_prefix("event: ") {
                        event_type = t.to_string();
                    } else if let Some(d) = line.strip_prefix("data: ") {
                        data = d.to_string();
                    }
                }
                (
                    event_type,
                    serde_json::from_str(&data).expect("data is json"),
                )
            })
            .collect();
        (converter, parsed)
    }

    fn two_tool_calls() -> Vec<Value> {
        vec![
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": "{\"command\":\"ls\"}"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": "{\"command\":\"ls\"}"}}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "Read", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_2",
                   "output_index": 1, "delta": "{\"path\":\"/a\"}"}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "Read", "arguments": "{\"path\":\"/a\"}"}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed", "usage": usage_fixture()}}),
        ]
    }

    fn text_only_turn() -> Vec<Value> {
        vec![
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "delta": "hello"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message"}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed", "usage": usage_fixture()}}),
        ]
    }

    fn unavailable_for(ids: &[&str]) -> Value {
        let tool_uses: serde_json::Map<String, Value> = ids
            .iter()
            .map(|id| {
                (
                    id.to_string(),
                    json!({"type": "unavailable", "reason": "unsupported"}),
                )
            })
            .collect();
        json!([{
            "type": "dangerous_tool_use",
            "status": {"type": "available", "tool_uses": tool_uses},
        }])
    }

    #[test]
    fn requested_safeguards_mark_every_streamed_tool_use_unavailable() {
        let (_, events) = run_with_safeguards(&two_tool_calls());
        let announced: Vec<&str> = events
            .iter()
            .filter(|(t, v)| t == "content_block_start" && v["content_block"]["type"] == "tool_use")
            .map(|(_, v)| v["content_block"]["id"].as_str().expect("tool id"))
            .collect();
        assert_eq!(announced, vec!["c1", "c2"]);
        let delta = &find(&events, "message_delta")["delta"];
        assert_eq!(delta["stop_reason"], "tool_use");
        assert_eq!(
            delta["safeguard_results"],
            unavailable_for(&announced),
            "every announced tool id is covered by a non-latching per-call `unavailable`"
        );
    }

    #[test]
    fn requested_safeguards_mark_every_aggregate_tool_use_unavailable() {
        let (converter, _) = run_with_safeguards(&two_tool_calls());
        let message = converter.into_message_json().expect("aggregate");
        let ids: Vec<&str> = message["content"]
            .as_array()
            .expect("content")
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| b["id"].as_str().expect("tool id"))
            .collect();
        assert_eq!(ids, vec!["c1", "c2"]);
        assert_eq!(message["safeguard_results"], unavailable_for(&ids));
    }

    #[test]
    fn unrequested_safeguards_leave_the_response_shape_untouched() {
        let (converter, events) = run(&two_tool_calls());
        for (t, v) in &events {
            assert!(
                !v.to_string().contains("safeguard_results"),
                "{t} must not carry safeguard_results: {v}"
            );
        }
        let message = converter.into_message_json().expect("aggregate");
        assert!(message.get("safeguard_results").is_none(), "{message}");
    }

    #[test]
    fn requested_safeguards_without_tool_uses_report_an_empty_available_map() {
        let (converter, events) = run_with_safeguards(&text_only_turn());
        let delta = &find(&events, "message_delta")["delta"];
        assert_eq!(delta["stop_reason"], "end_turn");
        assert_eq!(delta["safeguard_results"], unavailable_for(&[]));
        let message = converter.into_message_json().expect("aggregate");
        assert_eq!(message["safeguard_results"], unavailable_for(&[]));
    }

    #[test]
    fn tool_use_review_detector_reads_only_a_dangerous_tool_use_safeguard() {
        for (body, asks) in [
            (json!({"model": "x"}), false),
            (json!({"safeguards": {"type": "dangerous_tool_use"}}), false),
            (json!({"safeguards": []}), false),
            (json!({"safeguards": [{"type": "other"}]}), false),
            (Value::Null, false),
            (
                json!({"safeguards": [{"type": "other"},
                    {"type": "dangerous_tool_use", "classifier_context": {}}]}),
                true,
            ),
        ] {
            assert_eq!(requests_tool_use_review(&body), asks, "{body}");
        }
    }

    /// The streamed `safeguard_results` keys are EXACTLY the ids announced in
    /// every tool_use `content_block_start` — never an empty `""` key from a
    /// block wired before its `call_id` was known.
    fn assert_safeguard_keys_match_announced(events: &[(String, Value)]) {
        let announced: std::collections::BTreeSet<String> = events
            .iter()
            .filter(|(t, v)| t == "content_block_start" && v["content_block"]["type"] == "tool_use")
            .map(|(_, v)| {
                v["content_block"]["id"]
                    .as_str()
                    .expect("tool id")
                    .to_string()
            })
            .collect();
        let keys: std::collections::BTreeSet<String> = find(events, "message_delta")["delta"]
            ["safeguard_results"][0]["status"]["tool_uses"]
            .as_object()
            .expect("tool_uses map")
            .keys()
            .cloned()
            .collect();
        assert!(!keys.contains(""), "no empty key: {keys:?}");
        assert!(
            !announced.contains(""),
            "no empty announced id: {announced:?}"
        );
        assert_eq!(keys, announced, "keys == announced tool ids");
    }

    #[test]
    fn safeguard_keys_cover_a_tool_that_claims_the_wire_after_open_text() {
        // The text item is never closed by `output_item.done`, so the tool's
        // `output_item.added` is the first wire claim after text.
        let (_, events) = run_with_safeguards(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "msg_1", "type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "delta": "let me "}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "delta": "run it"}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 1, "delta": "{\"command\":\"ls\"}"}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": "{\"command\":\"ls\"}"}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed", "usage": usage_fixture()}}),
        ]);
        assert_eq!(
            find(&events, "message_delta")["delta"]["stop_reason"],
            "tool_use"
        );
        assert_safeguard_keys_match_announced(&events);
    }

    #[test]
    fn safeguard_keys_cover_a_buffered_tool_wired_in_the_terminal_flush() {
        // Same shape as `a_buffered_argumentless_tool_call_still_reaches_the_stream`:
        // c1 holds the wire, argumentless c2 is buffered and only gets its
        // `content_block_start` from the terminal flush.
        let (_, events) = run_with_safeguards(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": "{\"x\":1}"}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "now", "arguments": ""}}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_2", "type": "function_call", "call_id": "c2",
                            "name": "now", "arguments": ""}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "c1",
                            "name": "Bash", "arguments": "{\"x\":1}"}}),
            json!({"type": "response.completed",
                   "response": {"id": "r", "status": "completed",
                                "incomplete_details": null, "usage": usage_fixture()}}),
        ]);
        assert_eq!(
            streamed_tool_calls(&events)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            vec!["c1", "c2"],
            "both calls reach the wire"
        );
        assert_safeguard_keys_match_announced(&events);
    }
}
