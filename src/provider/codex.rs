//! Codex subscription gateway: native Responses and translated Anthropic
//! Messages share model policy, account headers and transport. Only Messages
//! requests translate the transcript and derive a shared-prefix cache key.
//!
//! Translation logic ported from CLIProxyAPI's `codex_claude_request.go` /
//! `codex_claude_response.go` shapes. The Anthropic passthrough never touches
//! this module — its byte-identity path is unchanged.

use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method};
use serde_json::Value;

use super::responses::{self, RequestPlan};
use super::responses_request::{self, ResponsesFlavor};
use super::{
    bearer, json_body, secret_header, strip_client_context_suffix, wrong_credential, ProviderError,
    ProviderRequest,
};
use crate::config::AccountCredential;

// The shared Responses machinery moved to `super::responses` (R5,
// docs/grok/spec.md); these re-exports keep this module's public surface —
// and its test suite — source-identical.
pub use super::responses::{
    estimate_input_tokens, estimate_section_tokens, ResponsesSseConverter as CodexSseConverter,
    RESPONSES_PATH,
};

/// The model when neither the request nor `config.codex.default_model` names
/// one this backend serves.
///
/// `gpt-5.6-sol` (2026-07-09 launch, flagship tier): probed against the
/// ChatGPT-account codex backend — bare `gpt-5.6` and `gpt-5.6-codex` are
/// rejected ("model is not supported when using Codex with a ChatGPT
/// account"); `gpt-5.6-sol` / `gpt-5.6-terra` are accepted. This model's real
/// input ceiling is ~1M, NOT the 372,000 the openai/codex model catalog lists
/// (that figure — and the earlier "369,755 pass / ~380k rejected" note — is
/// superseded): probes 2026-08-21 through the live daemon accepted 555,029,
/// ~801k, ~869k and 910,229 input tokens on `gpt-5.6-sol` and were rejected
/// at ~936k with the upstream error "Your input exceeds the context window
/// of this model". That matches OpenAI's published 1,050,000 total window for
/// the gpt-5.6 family, which is what the other family members are credited
/// with: `gpt-5.6-terra` was only probed to 555,029 accepted (no ceiling
/// found). gpt-5.5 is 272k.
pub const CODEX_MODEL: &str = "gpt-5.6-sol";

/// Request-shaping knobs for the Responses request, sourced from
/// `config.codex`. They mirror exactly what the codex CLI sets on the wire:
/// the model slug, `service_tier: "priority"` when `fast`, and a
/// `reasoning.effort` value.
#[derive(Debug, Clone)]
pub struct CodexShape {
    /// Model slug requested upstream.
    pub model: String,
    /// When `Some`, the model NAME reported to the client (Claude Code) in the
    /// synthesized Anthropic response — independent of `model`, which is what
    /// is actually requested upstream and what routing/dashboard/trace use.
    /// `None` (default) → report the real `model`. See
    /// [`crate::config::schema::CodexConfig::client_model`].
    pub client_model: Option<String>,
    /// `true` → send `service_tier: "priority"` (codex "fast" mode).
    pub fast: bool,
    /// `reasoning.effort` value (`none|minimal|low|medium|high|xhigh`), or
    /// `None` to omit the field and let the backend choose.
    pub effort: Option<String>,
}

#[cfg(test)]
impl Default for CodexShape {
    fn default() -> Self {
        Self {
            model: CODEX_MODEL.to_string(),
            client_model: None,
            fast: false,
            effort: None,
        }
    }
}

impl CodexShape {
    fn resolve(&self, model: &Value, reasoning: &Value) -> (String, Option<String>) {
        let model = resolve_upstream_model(model.as_str(), &self.model);
        let effort = resolve_reasoning_effort(reasoning, self.effort.as_deref(), &model);
        (model, effort)
    }

    /// Build from the on-disk codex config.
    pub fn from_config(codex: &crate::config::schema::CodexConfig) -> Self {
        Self {
            model: codex.default_model.clone(),
            client_model: codex.client_model.clone(),
            fast: codex.fast,
            effort: codex.reasoning_effort.clone(),
        }
    }
}

/// The codex provider: holds the upstream base URL, the (live-mutable) request
/// shape (model/fast/effort), and a per-process fallback id.
///
/// Every translated request sends ONE key as both `session-id` and
/// `prompt_cache_key` — the codex CLI's source notes that ChatGPT derives cache
/// affinity from the `session-id` header. The key is the translated request's
/// shared prefix ([`responses::prefix_cache_key`]: its upstream tools, else its
/// instructions), so requests that can reuse one cached prefix share a route.
/// The per-process id remains the native Responses frontend's fallback.
///
/// The CLI also sends back the header `x-codex-turn-state` and the routing cookies, so
/// that a turn stays on one server. llmux does not, because nothing is lost without:
/// of the tokens that the backend had just read, 0.7% were not taken from its prompt
/// cache in Claude Code's requests (29M tokens), and 1.6% in the CLI's own (16M,
/// 2026-12-29).
///
/// The shape is behind an `RwLock` so the dashboard can toggle fast/model/
/// effort on a running daemon (req8.1) without a restart: requests take a
/// read lock (uncontended on the hot path), the control endpoint takes a write
/// lock.
#[derive(Debug)]
pub struct CodexProvider {
    base_url: String,
    shape: std::sync::RwLock<CodexShape>,
    session_id: String,
}

impl CodexProvider {
    /// Construct with the default request shape (pinned [`CODEX_MODEL`]). Used by
    /// tests; production uses [`CodexProvider::with_shape`].
    #[cfg(test)]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_shape(base_url, CodexShape::default())
    }

    /// Construct with an explicit request shape (from `config.codex`).
    pub fn with_shape(base_url: impl Into<String>, shape: CodexShape) -> Self {
        Self {
            base_url: base_url.into(),
            shape: std::sync::RwLock::new(shape),
            session_id: responses::uuid_v4(),
        }
    }

    /// Snapshot the current request shape.
    pub fn shape(&self) -> CodexShape {
        self.shape.read().expect("codex shape lock").clone()
    }

    /// Replace the live request shape (dashboard fast/model/effort change).
    pub fn set_shape(&self, shape: CodexShape) {
        *self.shape.write().expect("codex shape lock") = shape;
    }

    /// The model slug this provider currently requests (for the activity log).
    pub fn model(&self) -> String {
        self.shape.read().expect("codex shape lock").model.clone()
    }

    /// The reasoning effort this provider currently sends (for the activity log).
    #[cfg(test)]
    pub fn effort(&self) -> Option<String> {
        self.shape.read().expect("codex shape lock").effort.clone()
    }

    /// The PER-REQUEST effective `(upstream model, reasoning effort, fast)` for
    /// `anthropic_body` under the live shape — the exact values
    /// [`Self::build_request`] would send upstream, for the activity log.
    /// Reuses [`effective_request_meta`] (no duplicated resolution). A non-JSON
    /// body (which would fail `build_request` anyway) falls back to the shape's
    /// own model/effort/fast.
    pub fn request_meta(&self, anthropic_body: &[u8]) -> (String, Option<String>, bool) {
        let shape = self.shape();
        let body = serde_json::from_slice::<Value>(anthropic_body).unwrap_or(Value::Null);
        effective_request_meta(&body, &shape)
    }

    pub fn endpoint(&self) -> &str {
        &self.base_url
    }

    /// Build the upstream Responses request from an Anthropic Messages body:
    /// translate the body, set the codex header set, inject the credential.
    /// Returns the request plus whether the CLIENT asked for streaming
    /// (upstream is always `stream: true`; non-stream clients get the
    /// aggregated result).
    pub fn build_request(
        &self,
        anthropic_body: &[u8],
        credential: &AccountCredential,
    ) -> Result<(ProviderRequest, bool), ProviderError> {
        self.build_request_with_shape(anthropic_body, credential, &self.shape())
    }

    // Check account kind before translating even a malformed client body.
    fn codex_auth(credential: &AccountCredential) -> Result<(&str, &str), ProviderError> {
        let AccountCredential::Codex {
            account_id,
            access_token,
            ..
        } = credential
        else {
            return Err(wrong_credential(credential, "codex"));
        };
        Ok((account_id, access_token))
    }

    /// A request-owned shape (auto-mode monitor) must not mutate dashboard defaults.
    pub fn build_request_with_shape(
        &self,
        anthropic_body: &[u8],
        credential: &AccountCredential,
        shape: &CodexShape,
    ) -> Result<(ProviderRequest, bool), ProviderError> {
        let auth = Self::codex_auth(credential)?;
        let body = json_body(anthropic_body)?;
        let (mut upstream_body, client_stream) =
            translate_request_with(&body, &self.session_id, shape)?;
        // Keyed by what goes on the wire: the translated tools/instructions.
        upstream_body["prompt_cache_key"] =
            Value::String(responses::prefix_cache_key(&upstream_body));
        Ok((self.wire_request(auth, &upstream_body)?, client_stream))
    }

    fn wire_request(
        &self,
        (account_id, access_token): (&str, &str),
        body: &Value,
    ) -> Result<ProviderRequest, ProviderError> {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, bearer(access_token)?);
        headers.insert("chatgpt-account-id", secret_header(account_id)?);
        headers.insert(
            "openai-beta",
            HeaderValue::from_static("responses=experimental"),
        );
        headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));
        // Translated bodies carry a prefix UUID. A missing or header-unsafe
        // native key falls back for routing only; never rewrite the client's key.
        let session = body["prompt_cache_key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .and_then(|key| HeaderValue::from_bytes(key.as_bytes()).ok())
            .map_or_else(|| HeaderValue::from_str(&self.session_id), Ok)
            .map_err(|err| ProviderError::Convert(err.to_string()))?;
        headers.insert("session-id", session);
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        Ok(ProviderRequest {
            method: Method::POST,
            path: RESPONSES_PATH.to_string(),
            headers,
            body: Bytes::from(body.to_string()),
        })
    }

    /// Native Responses frontend: retain conversation/reasoning/custom tools.
    /// Reuse the existing auth and model/effort/priority policy.
    pub fn build_responses_request(
        &self,
        input: &Value,
        credential: &AccountCredential,
    ) -> Result<ProviderRequest, ProviderError> {
        let auth = Self::codex_auth(credential)?;
        let shape = self.shape();
        let (model, effort) = shape.resolve(&input["model"], &input["reasoning"]);
        let mut body = input.clone();
        body["model"] = Value::String(model);
        body["stream"] = Value::Bool(true);
        body["store"] = Value::Bool(false);
        if let Some(text) = body["input"].as_str() {
            body["input"] =
                serde_json::json!([{"role":"user","content":[{"type":"input_text","text":text}]}]);
        }
        if body.get("instructions").is_none()
            && !body["input"]
                .as_array()
                .is_some_and(|items| items.iter().any(|i| i["type"] == "additional_tools"))
        {
            body["instructions"] = Value::String(String::new());
        }

        if let Some(effort) = effort {
            if !body["reasoning"].is_object() {
                body["reasoning"] = serde_json::json!({});
            }
            body["reasoning"]["effort"] = Value::String(wire_effort(effort));
        }
        if shape.fast {
            body["service_tier"] = Value::String("priority".into());
        }
        // Codex subscription rejects the public API output cap; match the
        // established Messages-side omission policy, documented at ingress.
        if let Some(object) = body.as_object_mut() {
            object.remove("max_output_tokens");
        }
        self.wire_request(auth, &body)
    }

    /// Fresh per-request stream converter, stamping responses with this
    /// provider's configured model slug — or the `client_model` override when
    /// set (what Claude Code sees; routing/dashboard/trace keep the real model).
    pub fn converter(&self) -> CodexSseConverter {
        let shape = self.shape();
        CodexSseConverter::with_model(shape.model).with_client_model(shape.client_model)
    }
}

// ---------------------------------------------------------------------------
// Request translation: Anthropic Messages → Responses API
// ---------------------------------------------------------------------------

/// [`translate_request_with`] the default [`CodexShape`].
#[cfg(test)]
pub fn translate_request(body: &Value, session_id: &str) -> Result<(Value, bool), ProviderError> {
    translate_request_with(body, session_id, &CodexShape::default())
}

/// Upstream slugs the ChatGPT-account codex backend is known to accept
/// (probed 2026-07-10; `gpt-5.6-luna` parses upstream but currently returns
/// "Model not found" — kept so it starts working the moment OpenAI enables
/// it; `gpt-6-astra` accepted by the same header set on the 2026-09-07 probe;
/// `gpt-6.1-sol`, `gpt-6-sol` and `gpt-6-luna` each answered HTTP 200 with
/// the slug echoed as `model` on a 2026-10-06 probe through the live daemon —
/// one 16-token request per slug, pinned via `POST /llmux/codex`).
/// `gpt-6.1-terra` (released 2026-10-26, openai/codex models.json @
/// caae161dd0c8) is not yet probed through the daemon — a live probe follows
/// the preview deploy; until then it is listed on the strength of models.json
/// and the live Codex server list, which names it for a ChatGPT account.
/// `gpt-6.2-sol` and `gpt-6.2-astra` (released 2026-11-17, models.json @
/// 6c0cee502d21) are listed on the same terms: the live Codex server list of
/// 2026-11-18 names both for a ChatGPT account. Before they were listed, a
/// 2026-11-18 probe through the daemon asked for `gpt-6.2-sol` and was served
/// by the configured pin (`gpt-6-astra`) — the silent substitution this list
/// exists to prevent. `gpt-6.3-astra` (released 2026-12-11, models.json @
/// 219674a394f6, priority 1; ChatGPT sign-in rolls out in stages) joined on
/// 2026-12-13 for the same reason: until then a request naming it was
/// silently served by the pin.
/// Requests naming one of these are forwarded VERBATIM; the bare generation
/// ids map to their flagship ([`GENERATION_ALIASES`]; the backend rejects
/// bare generation ids); any other requested model keeps the configured pin.
const PASSTHROUGH_MODELS: &[&str] = &[
    // Retired from the catalog 2026-11-19 (#309; the ChatGPT backend answers
    // 400 since 2026-10-14). Kept here so a request naming it gets that clear
    // 400 instead of silently running on the pin.
    "gpt-5.5",
    "gpt-5.5-codex",
    "gpt-5-codex",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-6.1-sol",
    // Not yet probed through the daemon (2026-11-10): a live probe follows
    // the preview deploy.
    "gpt-6.1-terra",
    // Not yet probed through the daemon as passthrough slugs (2026-11-18):
    // a live probe follows the preview deploy.
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    // Not probed through the daemon (sweep 2026-12-13).
    "gpt-6.3-astra",
];

/// Bare variant aliases → the NEWEST generation that ships that variant.
/// Routing classifies these to codex (see [`crate::routing`]); this table is
/// the ONE place to move an alias when a new generation ships the variant.
/// Per openai/codex models.json @ 219674a394f6 (2026-12-11): `astra` →
/// `gpt-6.3-astra` since 2026-12-13 (released 2026-12-11; `gpt-6.2-astra`
/// from 2026-11-18, `gpt-6-astra` before). Per models.json @ 6c0cee502d21
/// (2026-11-17): `sol` → `gpt-6.2-sol` since 2026-11-18 (`gpt-6.1-sol` from
/// 2026-10-06); generation 6.3 ships no sol. `luna` → `gpt-6-luna`
/// (2026-09-22). `terra` → `gpt-6.1-terra` since 2026-11-10 (models.json @
/// caae161dd0c8, released 2026-10-26); generations 6, 6.2 and 6.3 ship no
/// terra tier, so it stays there. Mirrors the alias ownership advertised by
/// [`crate::catalog`].
const VARIANT_ALIASES: &[(&str, &str)] = &[
    ("sol", "gpt-6.2-sol"),
    ("terra", "gpt-6.1-terra"),
    ("luna", "gpt-6-luna"),
    ("astra", "gpt-6.3-astra"),
];

/// Bare generation ids are rejected upstream ("model not available for this
/// account"), so each resolves to that generation's flagship tier. Like
/// generation 6, generation 6.3 ships only Astra, so `gpt-6.3` names it.
const GENERATION_ALIASES: &[(&str, &str)] = &[
    ("gpt-5.6", "gpt-5.6-sol"),
    ("gpt-6", "gpt-6-astra"),
    ("gpt-6.1", "gpt-6.1-sol"),
    ("gpt-6.2", "gpt-6.2-sol"),
    ("gpt-6.3", "gpt-6.3-astra"),
];

/// A reported model is a wire slug, never a request alias or a picker suffix.
pub(crate) fn known_model(id: &str) -> bool {
    PASSTHROUGH_MODELS.contains(&id)
}

/// The bare generation-6 id (kept named for [`supports_extended_efforts`]).
const GPT_6_GENERATION: &str = "gpt-6";

/// Strip one trailing `[1m]` from the requested model before resolving the
/// base slug; the bare variant aliases (`sol`/`terra`/`luna`/`astra`) map to
/// the newest generation of that variant ([`VARIANT_ALIASES`]); bare
/// generation ids (`gpt-5.6`/`gpt-6`/`gpt-6.1`/`gpt-6.2`/`gpt-6.3`) map to that generation's
/// flagship ([`GENERATION_ALIASES`]); known-valid slugs pass through (the
/// client's choice is honored — soma-work exposes sol/terra as distinct
/// user-selectable models); everything else (unknown ids, model-less requests)
/// keeps the configured pin.
fn resolve_upstream_model(requested: Option<&str>, pinned: &str) -> String {
    let Some(req) = requested else {
        return pinned.to_string();
    };
    let req = strip_client_context_suffix(req).to_ascii_lowercase();
    // Bare variant alias → newest generation of that variant.
    if let Some((_, slug)) = VARIANT_ALIASES.iter().find(|(alias, _)| *alias == req) {
        return (*slug).to_string();
    }
    // Bare generation id (rejected upstream) → that generation's flagship.
    if let Some((_, slug)) = GENERATION_ALIASES.iter().find(|(gen, _)| *gen == req) {
        return (*slug).to_string();
    }
    if known_model(&req) {
        return req;
    }
    pinned.to_string()
}

/// Effort values a request may carry. Per the openai/codex model catalog
/// (models-manager/models.json): the gpt-5.6 family supports
/// low/medium/high/xhigh/max (+ `ultra` on sol/terra/astra); gpt-5.5 tops out
/// at xhigh. none/minimal are documented CLI values. `ultra` is accepted from
/// a client but never sent: the clamp in [`resolve_reasoning_effort`] lands it
/// as `max`, the backend's strongest wire value. `persistent` (generation 6.3,
/// #349) is llmux's word for Codex's persistent mode; `disabled` is the same
/// level in Codex's wire spelling (a native Codex client sends it) and is read
/// as `persistent`.
const CODEX_EFFORT_VALUES: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    PERSISTENT_EFFORT,
    PERSISTENT_WIRE_EFFORT,
];

/// Codex's persistent mode as an effort level (openai/codex models.json @
/// 219674a lists it for `gpt-6.3-astra` only; the Codex picker shows it as
/// "Persistent").
pub const PERSISTENT_EFFORT: &str = "persistent";

/// The wire value of [`PERSISTENT_EFFORT`]: openai/codex
/// protocol/src/openai_models/reasoning_effort.rs — "Keep 'persistent' in
/// local settings; the Responses API calls it 'disabled'".
const PERSISTENT_WIRE_EFFORT: &str = "disabled";

/// Request header naming the effort for a client that cannot send it in
/// `output_config.effort` — Claude Code takes only low..max for `--effort`, so
/// a Claude Code client that wants `persistent` sets
/// `ANTHROPIC_CUSTOM_HEADERS="x-llmux-effort: persistent"`. Read on the codex
/// Messages path only ([`apply_effort_header`]); every other backend ignores it.
pub const EFFORT_HEADER: &str = "x-llmux-effort";

/// The request body with `output_config.effort` set from [`EFFORT_HEADER`] when
/// the header names a known codex effort. The body is returned unchanged when
/// the header is absent, unknown, or the body is not a JSON object — the same
/// request a client without the header sends. A configured (dashboard) effort
/// still wins: [`resolve_reasoning_effort`] reads this field only in bypass.
pub fn apply_effort_header<'a>(body: &'a [u8], headers: &HeaderMap) -> std::borrow::Cow<'a, [u8]> {
    use std::borrow::Cow;
    let Some(effort) = headers
        .get(EFFORT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| CODEX_EFFORT_VALUES.contains(&v.as_str()))
    else {
        return Cow::Borrowed(body);
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return Cow::Borrowed(body);
    };
    let Some(object) = value.as_object_mut() else {
        return Cow::Borrowed(body);
    };
    let config = object
        .entry("output_config")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !config.is_object() {
        *config = Value::Object(serde_json::Map::new());
    }
    config["effort"] = Value::String(effort);
    Cow::Owned(value.to_string().into_bytes())
}

/// Generation 6.3 (`gpt-6.3` or a `gpt-6.3-` variant) runs Codex's persistent
/// mode — the first generation whose models.json menu lists `persistent`
/// (fetched 2026-12-13). Exact-generation boundary, as in
/// [`supports_extended_efforts`]: `gpt-6.30-…` is not 6.3.
fn supports_persistent_effort(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m == "gpt-6.3" || m.starts_with("gpt-6.3-")
}

/// The effort as llmux names it: `disabled` (Codex's wire spelling) reads as
/// [`PERSISTENT_EFFORT`].
fn normalize_effort(effort: &str) -> String {
    let e = effort.trim().to_ascii_lowercase();
    if e == PERSISTENT_WIRE_EFFORT {
        PERSISTENT_EFFORT.to_string()
    } else {
        e
    }
}

/// Codex's per-turn instructions for a persistent turn — openai/codex
/// models.json @ 219674a, `gpt-6.3-astra` `model_messages.persistent_turn_budget`
/// (`budget_seconds` 86400, `refresh_interval_seconds` 43200), sent by the
/// Codex client as `<developer_instructions>…</developer_instructions>` plus
/// "The task deadline is {deadline}." (codex-rs core
/// `context/world_state/persistent_mode.rs`). The last sentence named Codex's
/// `clock.curr_time` tool; a Claude Code client has a shell instead. Codex's
/// longer `persistent_instructions` are not sent: they direct Codex-only tools
/// (`update_up_next`, `send_message_to_user_async`, automations).
const PERSISTENT_TURN_INSTRUCTIONS: &str = "# Instructions\n\n\
Be extremely persistent. Use your 24-hour time budget fully to produce the best answer you can. \
Keep improving and verifying your work before submitting your final answer.\n\n\
Before ending your turn, ask yourself what you would do next if the user simply replied \
\u{201c}keep going.\u{201d} If that would meaningfully improve, complete, or verify the requested \
result and is within scope, do it now and reassess.\n\n\
You will be given a deadline to complete your task. Make sure to be as thorough as possible \
within that time budget. You can check the current time with a shell command such as \
`date -u` after long periods of thinking.";

/// The persistent budget (Codex: 24 h) and its renewal step (Codex: 12 h).
const PERSISTENT_BUDGET_SECS: u64 = 86_400;
const PERSISTENT_REFRESH_SECS: u64 = 43_200;

/// The deadline a persistent turn is given: 24 h after the start of the current
/// 12-hour UTC window. Codex measures from the turn's start and renews every
/// 12 h; a proxy sees requests, not turns, so it anchors to the window — the
/// deadline is always 12–24 h away, as in Codex, and the text changes only
/// twice a day (it rides the tail of the input, after the cached prefix).
/// Codex's format: `%Y-%m-%d %H:%M:%S UTC`.
fn persistent_deadline(now_secs: u64) -> String {
    // On a 12-hour boundary: the hour is 00 or 12, minutes and seconds zero.
    let deadline = now_secs - now_secs % PERSISTENT_REFRESH_SECS + PERSISTENT_BUDGET_SECS;
    let (days, hour, _, _) = crate::calendar::split_secs(deadline);
    let (year, month, day) = crate::calendar::civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:00:00 UTC")
}

/// The developer message a persistent turn ends its input with.
fn persistent_turn_message(now_secs: u64) -> Value {
    serde_json::json!({
        "type": "message",
        "role": "developer",
        "content": [{
            "type": "input_text",
            "text": format!(
                "<developer_instructions>{PERSISTENT_TURN_INSTRUCTIONS}</developer_instructions>\n\nThe task deadline is {}.",
                persistent_deadline(now_secs)
            ),
        }],
    })
}

/// The wire value of an effort llmux resolved: [`PERSISTENT_EFFORT`] goes up as
/// `disabled`; every other level is its own wire value.
fn wire_effort(effort: String) -> String {
    if effort == PERSISTENT_EFFORT {
        PERSISTENT_WIRE_EFFORT.to_string()
    } else {
        effort
    }
}

/// Returns true when `model` belongs to a family that natively supports the
/// `max` / `ultra` reasoning levels (openai/codex models.json): the gpt-5.6
/// family, generation 6 (`gpt-6-astra` / `-sol` list low..ultra, `gpt-6-luna`
/// low..max), generation 6.1 (`gpt-6.1-sol`, low..ultra, catalog fetched
/// 2026-10-06; `gpt-6.1-terra`, low..ultra, fetched 2026-11-10) and
/// generation 6.2 (`gpt-6.2-sol` / `-astra`, low..ultra, fetched 2026-11-18)
/// and generation 6.3 (`gpt-6.3-astra`, low..ultra plus `persistent`, see
/// [`supports_persistent_effort`]; fetched 2026-12-13).
/// Luna's missing `ultra` is enforced by the catalog's effort menu, not here:
/// this gate only decides whether `max`/`ultra` clamp.
/// The boundary is exact-generation: `gpt-5.6` / `gpt-6` / `gpt-6.1` /
/// `gpt-6.2` / `gpt-6.3` themselves or a `gpt-5.6-` / `gpt-6-` / `gpt-6.1-` /
/// `gpt-6.2-` / `gpt-6.3-` variant. A bare `starts_with("gpt-5.6")` /
/// `starts_with("gpt-6")` would wrongly match hypothetical future
/// `gpt-5.60-...` / `gpt-60-...` / `gpt-6.20-...` / `gpt-6.30-...` /
/// `gpt-6.5-...` ids, whose effort support is unknown.
fn supports_extended_efforts(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m == "gpt-5.6"
        || m.starts_with("gpt-5.6-")
        || m == GPT_6_GENERATION
        || m.starts_with("gpt-6-")
        || m == "gpt-6.1"
        || m.starts_with("gpt-6.1-")
        || m == "gpt-6.2"
        || m.starts_with("gpt-6.2-")
        || m == "gpt-6.3"
        || m.starts_with("gpt-6.3-")
}

/// Per-request reasoning effort: a CONFIGURED shape effort (dashboard `e`
/// cycle / config `reasoning_effort`) OVERRIDES whatever the client sent —
/// that is what selecting a concrete value in the UI means (UI-3 U12).
/// Unset / "default" shape = BYPASS: the request's `output_config.effort`
/// (the Claude Agent SDK wire form, observed 2026-07-10) passes through.
/// `max` passes for the gpt-5.6 family and later (natively supported per the
/// codex model catalog) and clamps to `xhigh` for older models. `ultra` never
/// reaches the wire: it lands as `max` (see the clamp).
///
/// Precedence flipped 2026-07-15 (was request-wins): with request-wins a
/// configured effort was dead weight for Claude Code traffic, which always
/// sends `output_config.effort` — the operator's pick could never apply.
fn resolve_reasoning_effort(
    reasoning: &Value,
    shape_effort: Option<&str>,
    upstream_model: &str,
) -> Option<String> {
    let clamp = |e: String| {
        // `persistent` runs only where the model has Codex's persistent mode;
        // elsewhere it is the strongest level the model takes, like `ultra`
        // (its wire spelling `disabled` must not reach a model that could read
        // it as "no reasoning").
        let e = if e == PERSISTENT_EFFORT && !supports_persistent_effort(upstream_model) {
            "ultra".to_string()
        } else {
            e
        };
        if (e == "max" || e == "ultra") && !supports_extended_efforts(upstream_model) {
            "xhigh".to_string()
        } else if e == "ultra" {
            // `ultra` is a selection, not a wire value. The catalog lists it for
            // the sol / terra / astra tiers (not luna), but the codex backend
            // takes none..max only — probed 2026-11-02 on gpt-6-astra,
            // gpt-6.1-sol and gpt-5.6-terra: 400 "Invalid value: 'ultra'.
            // Supported values are: 'none', 'minimal', 'low', 'medium', 'high',
            // 'xhigh', and 'max'". The codex CLI resolves it before sending too
            // (openai/codex protocol/src/openai_models/reasoning_effort.rs: the
            // model's multi-agent effort, else max), because its "ultra" is max
            // reasoning plus automatic task delegation. llmux has no delegation
            // to add, so `ultra` lands as the strongest level the model takes:
            // `max` — on every tier, luna included.
            "max".to_string()
        } else {
            e
        }
    };
    let configured = shape_effort.and_then(|e| {
        let e = e.trim();
        if e.is_empty() || e.eq_ignore_ascii_case("default") {
            None // bypass — the client's value rides through below
        } else {
            Some(clamp(normalize_effort(e)))
        }
    });
    configured.or_else(|| {
        reasoning["effort"]
            .as_str()
            .map(normalize_effort)
            .filter(|e| CODEX_EFFORT_VALUES.contains(&e.as_str()))
            .map(clamp)
    })
}

/// The PER-REQUEST effective `(upstream model, reasoning effort, fast)` this
/// body would send upstream under `shape`, WITHOUT building the whole request —
/// the single source the activity log reads so its recorded model/effort/fast
/// equal what actually went on the wire. Mirrors [`translate_request_with`]
/// exactly: the model is the [`resolve_upstream_model`] result (a requested
/// `gpt-5.5` is recorded as `gpt-5.5` even when the shape pins `gpt-5.6-sol`,
/// and a FAILED request still names the model that failed); effort resolves
/// against that resolved model (so a `max` on an older model is recorded as the
/// clamped `xhigh`); native Responses can also request priority, while
/// translated Messages take the tier only from the dashboard.
pub fn effective_request_meta(body: &Value, shape: &CodexShape) -> (String, Option<String>, bool) {
    let (upstream_model, effort) = shape.resolve(&body["model"], &body["output_config"]);
    let fast = shape.fast
        || (body["_llmux_native_responses"] == true && body["service_tier"] == "priority");
    (upstream_model, effort, fast)
}

/// Translate an Anthropic Messages request body into a Responses API body.
/// Returns `(upstream_body, client_requested_stream)`. `shape` is the
/// configured model / fast tier / reasoning effort: known-valid slugs in
/// the request pass through verbatim (`resolve_upstream_model`); everything
/// else is rewritten to `shape.model`. Content translation and the
/// compatibility contract (images kept, `tool_choice` mapped, `max_tokens`
/// omitted + reported, unsupported content rejected) are
/// [`super::responses_request`]'s under [`ResponsesFlavor::Codex`] — see
/// `docs/responses-compatibility/spec.md`.
/// When `shape.fast`, `service_tier: "priority"` is added (the
/// wire value the codex CLI sends for fast mode); configured effort overrides
/// the client's `output_config.effort` ([`resolve_reasoning_effort`]).
pub fn translate_request_with(
    body: &Value,
    session_id: &str,
    shape: &CodexShape,
) -> Result<(Value, bool), ProviderError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    translate_request_at(body, session_id, shape, now)
}

/// The Codex client sends each model's default, which is `low` for every model
/// in its picker (openai/codex `models.json` @ 219674a and `client.rs` @
/// 2200e59, read 2026-12-23). An omitted value leaves the backend's own default.
const NATIVE_VERBOSITY: &str = "low";

/// [`translate_request_with`] at a given time (UNIX seconds): a persistent turn
/// ends its input with [`persistent_turn_message`] for that time.
fn translate_request_at(
    body: &Value,
    session_id: &str,
    shape: &CodexShape,
    now_secs: u64,
) -> Result<(Value, bool), ProviderError> {
    let (upstream_model, effort, _) = effective_request_meta(body, shape);
    if let Some(model) = body["model"].as_str() {
        if model != upstream_model {
            tracing::debug!(
                client_model = model,
                "codex: model rewritten to {}",
                upstream_model
            );
        }
    }
    // `persistent` survives the clamp only on a model with the mode. The turn
    // instructions are for agent turns — a request with tools. A tool-less
    // request (compaction, a summary, a title) is one generation: telling it to
    // use a 24-hour budget and keep going would only slow it, whether the
    // effort came from the request or from a configured override.
    let agent_turn = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty())
        && body.pointer("/tool_choice/type").and_then(Value::as_str) != Some("none");
    let persistent = effort.as_deref() == Some(PERSISTENT_EFFORT) && agent_turn;
    let (mut upstream, client_stream) = responses_request::build_responses_body(
        body,
        &RequestPlan {
            upstream_model: &upstream_model,
            effort: effort.map(wire_effort),
            priority_tier: shape.fast,
            include_encrypted_reasoning: true,
            session_id,
        },
        ResponsesFlavor::Codex,
    )?;
    if persistent {
        if let Some(input) = upstream["input"].as_array_mut() {
            input.push(persistent_turn_message(now_secs));
        }
    }
    upstream["text"]["verbosity"] = Value::String(NATIVE_VERBOSITY.into());
    // The Codex client asks for the reasoning of every turn on these models
    // (`use_responses_lite` in openai/codex `models.json` @ rust-v0.179.0).
    if supports_extended_efforts(&upstream_model) {
        upstream["reasoning"]["context"] = Value::String("all_turns".into());
    }
    Ok((upstream, client_stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::sse::{SseTransform, StreamUsage};
    use serde_json::json;

    fn codex_credential() -> AccountCredential {
        AccountCredential::Codex {
            account_id: "acct-1".into(),
            access_token: "at-codex".into(),
            refresh_token: "rt-codex".into(),
            expires_at_ms: u64::MAX,
            last_refresh_ms: None,
        }
    }

    // ---- request translation ----

    #[test]
    fn translate_simple_text_request() {
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1024,
            "stream": true,
            "system": "You are helpful.",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [{"type": "text", "text": "hello"}]},
                {"role": "user", "content": [{"type": "text", "text": "again"}]}
            ]
        });
        let (upstream, client_stream) = translate_request(&body, "sess-1").expect("translate");
        assert!(client_stream);
        assert_eq!(upstream["model"], CODEX_MODEL, "model always rewritten");
        assert_eq!(upstream["instructions"], "You are helpful.");
        assert_eq!(upstream["stream"], true);
        assert_eq!(upstream["store"], false);
        // A tool-LESS request now omits the `tools`/`tool_choice`/
        // `parallel_tool_calls` trio (there is nothing to choose or
        // parallelize, and xAI rejects a choice without tools) — previously
        // this body shipped `tools: []` + `parallel_tool_calls: true`.
        assert!(upstream.get("parallel_tool_calls").is_none());
        assert!(upstream.get("tools").is_none());
        assert_eq!(upstream["prompt_cache_key"], "sess-1");
        assert_eq!(upstream["include"][0], "reasoning.encrypted_content");
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "hi");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[1]["content"][0]["text"], "hello");
        assert_eq!(input[2]["content"][0]["text"], "again");
    }

    // PROV-10: Anthropic `max_tokens` is not part of the Responses API request
    // and must be dropped — the upstream body carries no `max_tokens` field.
    #[test]
    fn translate_drops_max_tokens_from_upstream() {
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (upstream, _) =
            translate_request_with(&body, "sess-1", &CodexShape::default()).expect("translate");
        assert!(
            upstream.get("max_tokens").is_none(),
            "max_tokens must not be forwarded to the codex responses API, got {upstream:?}"
        );
        assert!(
            upstream.get("max_output_tokens").is_none(),
            "nor under the Responses name — the codex OAuth backend answers \
             `400 Unsupported parameter: max_output_tokens` (live receipt)"
        );
    }

    #[test]
    fn shape_sets_configurable_model_fast_tier_and_effort() {
        // An UNKNOWN client model keeps the configured pin (pass-through only
        // applies to known-valid upstream slugs).
        let body =
            json!({ "model": "my-custom-alias", "messages": [{"role":"user","content":"hi"}] });
        let shape = CodexShape {
            model: "gpt-5.5-codex".to_string(),
            client_model: None,
            fast: true,
            effort: Some("XHIGH".to_string()),
        };
        let (upstream, _) = translate_request_with(&body, "s", &shape).expect("translate");
        assert_eq!(upstream["model"], "gpt-5.5-codex", "model is config-driven");
        // codex stores "fast" but sends service_tier=priority on the wire.
        assert_eq!(upstream["service_tier"], "priority");
        // effort lowercased into reasoning.effort.
        assert_eq!(upstream["reasoning"]["effort"], "xhigh");
    }

    #[test]
    fn known_slugs_pass_through_and_bare_gpt56_maps_to_sol() {
        // Known-valid upstream slugs are forwarded verbatim — the client's
        // model choice is honored even when it differs from the pin.
        for slug in [
            "gpt-5.5",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-6-astra",
        ] {
            let body = json!({ "model": slug, "messages": [{"role":"user","content":"hi"}] });
            let (upstream, _) =
                translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
            assert_eq!(upstream["model"], slug, "known slug passes through");
        }
        // The bare gpt-5.6 id is rejected upstream — mapped to the sol tier.
        let body = json!({ "model": "GPT-5.6", "messages": [{"role":"user","content":"hi"}] });
        let (upstream, _) =
            translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
        assert_eq!(upstream["model"], "gpt-5.6-sol");
        // Same for the bare gpt-6 id, whose generation has a single tier.
        let body = json!({ "model": "GPT-6", "messages": [{"role":"user","content":"hi"}] });
        let (upstream, _) =
            translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
        assert_eq!(upstream["model"], "gpt-6-astra");
        // Model-less requests keep the pin.
        let body = json!({ "messages": [{"role":"user","content":"hi"}] });
        let (upstream, _) =
            translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
        assert_eq!(upstream["model"], CODEX_MODEL);
    }

    #[test]
    fn bare_variant_aliases_resolve_to_latest_generation() {
        // Variant aliases map to the NEWEST generation shipping that variant
        // (models.json @ 219674a, 2026-12-11): `astra` → gpt-6.3-astra since
        // 2026-12-13, `sol` → gpt-6.2-sol since 2026-11-18, `luna` →
        // gpt-6-luna; `terra` → gpt-6.1-terra since 2026-11-10 (models.json @
        // caae161dd0c8; 6.2 and 6.3 have no terra). Bare generation ids name
        // their own generation's flagship. Case-insensitive, regardless of
        // the configured pin.
        for (alias, expected) in [
            ("sol", "gpt-6.2-sol"),
            ("SOL", "gpt-6.2-sol"),
            ("terra", "gpt-6.1-terra"),
            ("TERRA", "gpt-6.1-terra"),
            ("luna", "gpt-6-luna"),
            ("LUNA", "gpt-6-luna"),
            ("astra", "gpt-6.3-astra"),
            ("ASTRA", "gpt-6.3-astra"),
            ("gpt-6", "gpt-6-astra"),
            ("gpt-6.1", "gpt-6.1-sol"),
            ("gpt-6.2", "gpt-6.2-sol"),
            ("GPT-6.2", "gpt-6.2-sol"),
            ("gpt-6.3", "gpt-6.3-astra"),
            ("GPT-6.3", "gpt-6.3-astra"),
            ("gpt-6.3-astra", "gpt-6.3-astra"),
            ("gpt-5.6", "gpt-5.6-sol"),
            ("gpt-6-sol", "gpt-6-sol"),
            ("gpt-6-luna", "gpt-6-luna"),
            ("gpt-6.2-sol", "gpt-6.2-sol"),
            ("gpt-6.2-astra", "gpt-6.2-astra"),
            ("gpt-6.1-terra", "gpt-6.1-terra"),
            // The superseded owners stay addressable by their full ids.
            ("gpt-6.1-sol", "gpt-6.1-sol"),
            ("gpt-6-astra", "gpt-6-astra"),
            ("gpt-5.6-terra", "gpt-5.6-terra"),
        ] {
            let body = json!({ "model": alias, "messages": [{"role":"user","content":"hi"}] });
            let (upstream, _) =
                translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
            assert_eq!(upstream["model"], expected, "alias {alias} → {expected}");
        }
    }

    #[test]
    fn gpt_6_1_terra_resolves_and_keeps_the_extended_effort_menu() {
        // `terra` moved to gpt-6.1-terra on 2026-11-10. Every spelling a
        // client may send — the bare alias, the full id, either with the
        // `[1m]` context suffix — reaches upstream as `gpt-6.1-terra`, and is
        // RECORDED as that slug (accounting prices off it), whatever the pin.
        let provider = CodexProvider::with_shape(
            "https://chatgpt.com/backend-api/codex",
            CodexShape {
                model: "gpt-5.6-sol".to_string(),
                client_model: None,
                fast: false,
                effort: None,
            },
        );
        for requested in [
            "terra",
            "terra[1m]",
            "gpt-6.1-terra",
            "gpt-6.1-terra[1m]",
            "  GPT-6.1-Terra[1M] ",
        ] {
            assert_eq!(
                resolve_upstream_model(Some(requested), CODEX_MODEL),
                "gpt-6.1-terra",
                "{requested}"
            );
            let body = json!({ "model": requested, "messages": [{"role":"user","content":"hi"}] });
            let (upstream, _) =
                translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
            assert_eq!(upstream["model"], "gpt-6.1-terra", "{requested}");
            let (model, _, _) = provider.request_meta(body.to_string().as_bytes());
            assert_eq!(model, "gpt-6.1-terra", "{requested} recorded");
        }
        // models.json lists low..ultra for gpt-6.1-terra, like 6.1-sol: `max`
        // passes unclamped and `ultra` lands as `max` (the backend takes
        // none..max only, probe 2026-11-02) — from the request and from a
        // configured effort alike.
        assert!(supports_extended_efforts("gpt-6.1-terra"));
        for (sent, wire) in [("max", "max"), ("ultra", "max"), ("xhigh", "xhigh")] {
            for model in ["terra", "gpt-6.1-terra[1m]"] {
                let body = json!({
                    "model": model,
                    "output_config": { "effort": sent },
                    "messages": [{"role":"user","content":"hi"}],
                });
                let (upstream, _) =
                    translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
                assert_eq!(upstream["reasoning"]["effort"], wire, "{sent} on {model}");
            }
            let shape = CodexShape {
                model: CODEX_MODEL.to_string(),
                client_model: None,
                fast: false,
                effort: Some(sent.to_string()),
            };
            let body = json!({ "model": "terra", "messages": [{"role":"user","content":"hi"}] });
            let (model, effort, _) = effective_request_meta(&body, &shape);
            assert_eq!(model, "gpt-6.1-terra");
            assert_eq!(effort.as_deref(), Some(wire), "configured {sent}");
        }
    }

    #[test]
    fn gpt_6_2_sol_and_astra_resolve_and_keep_the_extended_effort_menu() {
        // `sol` → gpt-6.2-sol since 2026-11-18 (`astra` named gpt-6.2-astra
        // from then until 2026-12-13, now gpt-6.3-astra); the bare `gpt-6.2`
        // generation id names sol. Every spelling a client may send — alias,
        // generation id, full id, with or without the `[1m]` context suffix
        // — reaches upstream as the 6.2 slug and is RECORDED as it
        // (accounting prices off it), whatever the pin. Before the slugs were
        // passthrough, a probe through the daemon asked for `gpt-6.2-sol` and
        // was served by the pin `gpt-6-astra`.
        let provider = CodexProvider::with_shape(
            "https://chatgpt.com/backend-api/codex",
            CodexShape {
                model: "gpt-6-astra".to_string(),
                client_model: None,
                fast: false,
                effort: None,
            },
        );
        for (requested, expected) in [
            ("sol", "gpt-6.2-sol"),
            ("sol[1m]", "gpt-6.2-sol"),
            ("gpt-6.2", "gpt-6.2-sol"),
            ("gpt-6.2[1m]", "gpt-6.2-sol"),
            ("gpt-6.2-sol", "gpt-6.2-sol"),
            ("gpt-6.2-sol[1m]", "gpt-6.2-sol"),
            ("  GPT-6.2-Sol[1M] ", "gpt-6.2-sol"),
            ("gpt-6.2-astra", "gpt-6.2-astra"),
            ("gpt-6.2-astra[1m]", "gpt-6.2-astra"),
            ("  GPT-6.2-Astra[1M] ", "gpt-6.2-astra"),
        ] {
            assert_eq!(
                resolve_upstream_model(Some(requested), "gpt-6-astra"),
                expected,
                "{requested}"
            );
            let body = json!({ "model": requested, "messages": [{"role":"user","content":"hi"}] });
            let (upstream, _) =
                translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
            assert_eq!(upstream["model"], expected, "{requested}");
            let (model, _, _) = provider.request_meta(body.to_string().as_bytes());
            assert_eq!(model, expected, "{requested} recorded");
        }
        // Look-alikes are unknown ids and keep the pin.
        for unknown in [
            "gpt-6.2-terra",
            "gpt-6.2-luna",
            "gpt-6.20-sol",
            "gpt-6.2-solx",
        ] {
            assert_eq!(
                resolve_upstream_model(Some(unknown), "gpt-6-astra"),
                "gpt-6-astra",
                "{unknown}"
            );
        }
        // models.json lists low..ultra for both: `max` passes unclamped and
        // `ultra` lands as `max` (the backend takes none..max only, probe
        // 2026-11-02) — from the request and from a configured effort alike.
        for model in ["gpt-6.2", "gpt-6.2-sol", "gpt-6.2-astra"] {
            assert!(supports_extended_efforts(model), "{model}");
        }
        for (sent, wire) in [("max", "max"), ("ultra", "max"), ("xhigh", "xhigh")] {
            for model in ["sol", "gpt-6.2-astra", "gpt-6.2-astra[1m]"] {
                let body = json!({
                    "model": model,
                    "output_config": { "effort": sent },
                    "messages": [{"role":"user","content":"hi"}],
                });
                let (upstream, _) =
                    translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
                assert_eq!(upstream["reasoning"]["effort"], wire, "{sent} on {model}");
            }
            let shape = CodexShape {
                model: CODEX_MODEL.to_string(),
                client_model: None,
                fast: false,
                effort: Some(sent.to_string()),
            };
            let body =
                json!({ "model": "gpt-6.2-astra", "messages": [{"role":"user","content":"hi"}] });
            let (model, effort, _) = effective_request_meta(&body, &shape);
            assert_eq!(model, "gpt-6.2-astra");
            assert_eq!(effort.as_deref(), Some(wire), "configured {sent}");
        }
    }

    #[test]
    fn gpt_6_3_astra_resolves_and_keeps_the_extended_effort_menu() {
        // `astra` → gpt-6.3-astra since 2026-12-13 (models.json @ 219674a,
        // released 2026-12-11); the bare `gpt-6.3` generation id names it too
        // (6.3 ships only Astra). Every spelling reaches upstream as
        // `gpt-6.3-astra` and is RECORDED as it, whatever the pin. Before the
        // slug was passthrough it was silently served by the codex pin — the
        // 2026-11-18 failure the 6.2 slugs had.
        let provider = CodexProvider::with_shape(
            "https://chatgpt.com/backend-api/codex",
            CodexShape {
                model: "gpt-6.2-sol".to_string(),
                client_model: None,
                fast: false,
                effort: None,
            },
        );
        for requested in [
            "astra",
            "astra[1m]",
            "ASTRA",
            "gpt-6.3",
            "gpt-6.3[1m]",
            "gpt-6.3-astra",
            "gpt-6.3-astra[1m]",
            "  GPT-6.3-Astra[1M] ",
        ] {
            assert_eq!(
                resolve_upstream_model(Some(requested), "gpt-6.2-sol"),
                "gpt-6.3-astra",
                "{requested}"
            );
            let body = json!({ "model": requested, "messages": [{"role":"user","content":"hi"}] });
            let (upstream, _) =
                translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
            assert_eq!(upstream["model"], "gpt-6.3-astra", "{requested}");
            let (model, _, _) = provider.request_meta(body.to_string().as_bytes());
            assert_eq!(model, "gpt-6.3-astra", "{requested} recorded");
            // What is recorded prices at the 6.3 Astra row ($8 / $40), not
            // the codex group fallback ($5 / $30).
            let price =
                crate::pricing::price_for("codex", &model, &std::collections::HashMap::new())
                    .expect("priced");
            assert_eq!((price.input, price.output), (8.0, 40.0), "{requested}");
        }
        // Look-alikes and tiers 6.3 does not ship are unknown ids: the pin.
        for unknown in [
            "gpt-6.3-sol",
            "gpt-6.3-terra",
            "gpt-6.3-luna",
            "gpt-6.30-astra",
            "gpt-6.3-astrax",
        ] {
            assert_eq!(
                resolve_upstream_model(Some(unknown), "gpt-6.2-sol"),
                "gpt-6.2-sol",
                "{unknown}"
            );
        }
        // models.json lists low..ultra (+ `persistent`, not modelled, #349):
        // `max` passes unclamped and `ultra` lands as `max` — from the
        // request and from a configured effort alike.
        for model in ["gpt-6.3", "gpt-6.3-astra", "GPT-6.3-ASTRA"] {
            assert!(supports_extended_efforts(model), "{model}");
        }
        for (sent, wire) in [("max", "max"), ("ultra", "max"), ("xhigh", "xhigh")] {
            for model in ["astra", "gpt-6.3", "gpt-6.3-astra[1m]"] {
                let body = json!({
                    "model": model,
                    "output_config": { "effort": sent },
                    "messages": [{"role":"user","content":"hi"}],
                });
                let (upstream, _) =
                    translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
                assert_eq!(upstream["reasoning"]["effort"], wire, "{sent} on {model}");
            }
            let shape = CodexShape {
                model: CODEX_MODEL.to_string(),
                client_model: None,
                fast: false,
                effort: Some(sent.to_string()),
            };
            let body = json!({ "model": "astra", "messages": [{"role":"user","content":"hi"}] });
            let (model, effort, _) = effective_request_meta(&body, &shape);
            assert_eq!(model, "gpt-6.3-astra");
            assert_eq!(effort.as_deref(), Some(wire), "configured {sent}");
        }
    }

    #[test]
    fn client_context_suffix_is_stripped_before_resolution() {
        // Claude Code parses `[1m]` out of the model string client-side, but a
        // raw client (curl/SDK) sends it verbatim. Stripping it first keeps
        // every resolution path — passthrough, bare generation, variant alias
        // — working, instead of silently degrading to the pin.
        for (requested, expected) in [
            ("gpt-5.6-sol[1m]", "gpt-5.6-sol"),
            ("gpt-5.6-terra[1m]", "gpt-5.6-terra"),
            ("sol[1m]", "gpt-6.2-sol"),
            ("gpt-6.1-sol[1m]", "gpt-6.1-sol"),
            ("terra[1m]", "gpt-6.1-terra"),
            ("gpt-6.1-terra[1m]", "gpt-6.1-terra"),
            ("gpt-5.6[1m]", "gpt-5.6-sol"),
            ("gpt-5.5[1m]", "gpt-5.5"),
            ("  GPT-5.6-Sol[1M]  ", "gpt-5.6-sol"),
            ("gpt-6-astra[1m]", "gpt-6-astra"),
            ("astra[1m]", "gpt-6.3-astra"),
            ("gpt-6.3-astra[1m]", "gpt-6.3-astra"),
            ("gpt-6.3[1m]", "gpt-6.3-astra"),
            ("gpt-6.2-astra[1m]", "gpt-6.2-astra"),
            ("gpt-6[1m]", "gpt-6-astra"),
        ] {
            assert_eq!(
                resolve_upstream_model(Some(requested), CODEX_MODEL),
                expected,
                "{requested} → {expected}"
            );
        }
        // Unknown-with-suffix keeps the pin, exactly like unknown without it.
        assert_eq!(
            resolve_upstream_model(Some("foo[1m]"), CODEX_MODEL),
            CODEX_MODEL
        );
        // The suffix never reaches upstream.
        let body =
            json!({ "model": "gpt-5.6-sol[1m]", "messages": [{"role":"user","content":"hi"}] });
        let (upstream, _) =
            translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
        assert_eq!(upstream["model"], "gpt-5.6-sol");
    }

    #[test]
    fn suffixed_model_keeps_the_extended_effort_menu() {
        // Effort clamping resolves against the STRIPPED model, so `max` stays
        // `max` on `gpt-5.6-sol[1m]` (it would clamp to xhigh if the suffixed
        // id fell back to an unknown/older model).
        let body = json!({
            "model": "gpt-5.6-sol[1m]",
            "output_config": { "effort": "max" },
            "messages": [{"role":"user","content":"hi"}],
        });
        let (upstream, _) =
            translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "max");
    }

    #[test]
    fn request_meta_surfaces_per_request_effective_value() {
        // BYPASS shape (no configured effort): the client's value rides
        // through, including the clamp — `max` on gpt-5.5 (no extended
        // efforts) → `xhigh`.
        let bypass = CodexShape {
            model: "gpt-5.5".to_string(),
            client_model: None,
            fast: true,
            effort: None,
        };
        let body = json!({
            "model": "gpt-5.5",
            "output_config": { "effort": "max" },
            "messages": [{"role":"user","content":"hi"}],
        });
        let (model, effort, fast) = effective_request_meta(&body, &bypass);
        assert_eq!(model, "gpt-5.5");
        assert_eq!(effort.as_deref(), Some("xhigh"), "max clamps on gpt-5.5");
        assert!(fast, "fast mirrors the shape flag");

        // A CONFIGURED shape effort overrides the request (UI-3 U12) and the
        // alias resolves in the meta too.
        let pinned = CodexShape {
            effort: Some("low".to_string()),
            ..bypass.clone()
        };
        let body = json!({
            "model": "sol",
            "output_config": { "effort": "max" },
            "messages": [{"role":"user","content":"hi"}],
        });
        let (model, effort, _) = effective_request_meta(&body, &pinned);
        assert_eq!(model, "gpt-6.2-sol", "alias resolved in the recorded meta");
        assert_eq!(
            effort.as_deref(),
            Some("low"),
            "configured effort overrides"
        );
    }

    #[test]
    fn request_meta_records_the_resolved_model_not_the_shape_pin() {
        // Live regression: with the shape pinned to gpt-5.6-sol, a request for
        // gpt-5.5 was recorded as gpt-5.6-sol in the activity log even though
        // gpt-5.5 is what actually went upstream (and what the response
        // echoed). The recorded model must be the per-request resolved slug.
        let provider = CodexProvider::with_shape(
            "https://chatgpt.com/backend-api/codex",
            CodexShape {
                model: "gpt-5.6-sol".to_string(),
                client_model: None,
                fast: false,
                effort: None,
            },
        );
        let body = br#"{"model":"gpt-5.5","messages":[{"role":"user","content":"hi"}]}"#;
        let (model, _, _) = provider.request_meta(body);
        assert_eq!(model, "gpt-5.5", "resolved request model, not the pin");

        // A luna request must be RECORDED as the resolved luna slug (the
        // newest luna generation) — that is exactly what the operator needs
        // to see when it fails upstream.
        let body = br#"{"model":"luna","messages":[{"role":"user","content":"hi"}]}"#;
        let (model, _, _) = provider.request_meta(body);
        assert_eq!(model, "gpt-6-luna");

        // Unknown / absent request models keep the pin.
        let body = br#"{"model":"my-alias","messages":[{"role":"user","content":"hi"}]}"#;
        let (model, _, _) = provider.request_meta(body);
        assert_eq!(model, "gpt-5.6-sol");
        let (model, _, _) = provider.request_meta(b"not json");
        assert_eq!(model, "gpt-5.6-sol", "non-JSON body falls back to the pin");
    }

    #[test]
    fn request_meta_records_gpt_6_astra_for_every_alias_form() {
        // The alias→accounting contract: whatever the client types, the model
        // RECORDED (and therefore priced — `crate::pricing` keys off this
        // string) is the slug that actually went upstream. An alias must never
        // be recorded verbatim: `astra` has no price row, and the pin must
        // never be recorded as astra either (that would invent a $10/$50
        // charge for a $4/$20 request). The bare `astra` named gpt-6.2-astra
        // from 2026-11-18 and names gpt-6.3-astra since 2026-12-13; the
        // generation id and the full ids keep gpt-6-astra.
        let provider = CodexProvider::with_shape(
            "https://chatgpt.com/backend-api/codex",
            CodexShape {
                model: "gpt-5.6-sol".to_string(),
                client_model: None,
                fast: false,
                effort: None,
            },
        );
        for (requested, expected) in [
            ("astra", "gpt-6.3-astra"),
            ("ASTRA", "gpt-6.3-astra"),
            ("gpt-6", "gpt-6-astra"),
            ("gpt-6-astra", "gpt-6-astra"),
            ("gpt-6-astra[1m]", "gpt-6-astra"),
        ] {
            let body = format!(
                r#"{{"model":"{requested}","messages":[{{"role":"user","content":"hi"}}]}}"#
            );
            let (model, _, _) = provider.request_meta(body.as_bytes());
            assert_eq!(
                model, expected,
                "{requested} is recorded as the resolved upstream slug"
            );
        }
        // `gpt-6-sol` / `gpt-6-luna` exist since 2026-09-22 (models.json
        // PR #47332) and pass through; `gpt-6-terra` was never shipped, so it
        // is an unknown id and keeps the configured pin. Accounting then sees
        // gpt-5.6-sol — the model that really runs — not an astra-priced
        // phantom.
        let body = br#"{"model":"gpt-6-sol","messages":[{"role":"user","content":"hi"}]}"#;
        let (model, _, _) = provider.request_meta(body);
        assert_eq!(
            model, "gpt-6-sol",
            "gpt-6-sol is a real tier since 2026-09-22"
        );
        for absent in ["gpt-6-terra", "gpt-6.1-astra"] {
            assert_eq!(
                resolve_upstream_model(Some(absent), CODEX_MODEL),
                CODEX_MODEL
            );
        }
    }

    #[test]
    fn ultra_clamps_to_max_on_luna_from_both_sources() {
        // Client-supplied `ultra` on a luna model.
        let body = json!({
            "model": "gpt-6-luna",
            "output_config": { "effort": "ultra" },
            "messages": [{"role":"user","content":"hi"}]
        });
        let (model, effort, _) = effective_request_meta(&body, &CodexShape::default());
        assert_eq!(model, "gpt-6-luna");
        assert_eq!(effort.as_deref(), Some("max"), "luna has no ultra tier");
        // Configured `ultra` on the 5.6 luna, via the alias.
        let shape = CodexShape {
            model: CODEX_MODEL.to_string(),
            client_model: None,
            fast: false,
            effort: Some("ultra".into()),
        };
        let body = json!({ "model": "gpt-5.6-luna", "messages": [{"role":"user","content":"hi"}] });
        let (_, effort, _) = effective_request_meta(&body, &shape);
        assert_eq!(effort.as_deref(), Some("max"));
        // On the tiers that list it, `ultra` lands as `max` too: the backend
        // rejects `ultra` on the wire (probe 2026-11-02).
        for m in [
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-sol",
            "gpt-6-astra",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
        ] {
            let body = json!({
                "model": m,
                "output_config": { "effort": "ultra" },
                "messages": [{"role":"user","content":"hi"}]
            });
            let (_, effort, _) = effective_request_meta(&body, &CodexShape::default());
            assert_eq!(effort.as_deref(), Some("max"), "{m}");
            // ...and the request that goes upstream says max, never ultra.
            let (upstream, _) =
                translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
            assert_eq!(upstream["reasoning"]["effort"], "max", "{m}");
        }
        // Below the extended families it still clamps to xhigh.
        let body = json!({
            "model": "gpt-5.5",
            "output_config": { "effort": "ultra" },
            "messages": [{"role":"user","content":"hi"}]
        });
        let (_, effort, _) = effective_request_meta(&body, &CodexShape::default());
        assert_eq!(effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn request_output_config_effort_wins_over_shape_and_maps_max() {
        // The Claude Agent SDK carries session effort as output_config.effort;
        // with NO configured override (bypass) it rides through.
        let shape = CodexShape {
            model: CODEX_MODEL.to_string(),
            client_model: None,
            fast: false,
            effort: None,
        };
        let body = json!({
            "model": "gpt-5.6-sol",
            "output_config": { "effort": "HIGH" },
            "messages": [{"role":"user","content":"hi"}],
        });
        let (upstream, _) = translate_request_with(&body, "s", &shape).expect("translate");
        assert_eq!(
            upstream["reasoning"]["effort"], "high",
            "bypass: request effort rides through"
        );

        // A configured effort OVERRIDES the request (UI-3 U12).
        let pinned = CodexShape {
            effort: Some("xhigh".to_string()),
            ..shape.clone()
        };
        let (upstream, _) = translate_request_with(&body, "s", &pinned).expect("translate");
        assert_eq!(
            upstream["reasoning"]["effort"], "xhigh",
            "configured effort overrides the request"
        );

        // The gpt-5.6 family natively supports max (codex catalog) — it passes
        // through unclamped; `ultra` is not a wire value and lands as max.
        for (e, wire) in [("max", "max"), ("ultra", "max")] {
            let body = json!({
                "model": "gpt-5.6-sol",
                "output_config": { "effort": e },
                "messages": [{"role":"user","content":"hi"}],
            });
            let (upstream, _) = translate_request_with(&body, "s", &shape).expect("translate");
            assert_eq!(upstream["reasoning"]["effort"], wire, "{e}");
        }

        // Older models top out at xhigh — max clamps.
        let body = json!({
            "model": "gpt-5.5",
            "output_config": { "effort": "max" },
            "messages": [{"role":"user","content":"hi"}],
        });
        let (upstream, _) = translate_request_with(&body, "s", &shape).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "xhigh");

        // Invalid request efforts under bypass yield no reasoning field at
        // all (nothing valid to ride through); with a configured override
        // the override applies regardless.
        let body = json!({
            "model": "gpt-5.6-sol",
            "output_config": { "effort": "turbo" },
            "messages": [{"role":"user","content":"hi"}],
        });
        let (upstream, _) = translate_request_with(&body, "s", &shape).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], serde_json::Value::Null);
        let (upstream, _) = translate_request_with(&body, "s", &pinned).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "xhigh");
    }

    #[test]
    fn extended_efforts_boundary_is_exact_generation_not_a_bare_prefix() {
        // gpt-5.6 itself and its `-` variants get max/ultra.
        assert!(supports_extended_efforts("gpt-5.6"));
        assert!(supports_extended_efforts("gpt-5.6-sol"));
        assert!(supports_extended_efforts("GPT-5.6-TERRA"));
        // Generation 6 (single astra tier) has the same six-level menu.
        assert!(supports_extended_efforts("gpt-6"));
        assert!(supports_extended_efforts("gpt-6-astra"));
        assert!(supports_extended_efforts("GPT-6-ASTRA"));
        // A hypothetical future gpt-5.60 must NOT match the 5.6 boundary —
        // its effort support is unknown, so `max` clamps like any other model.
        assert!(!supports_extended_efforts("gpt-5.60-sol"));
        assert!(!supports_extended_efforts("gpt-5.60"));
        assert!(!supports_extended_efforts("gpt-5.5"));
        // Same boundary on generation 6: neither a wider `gpt-60-` nor a newer
        // `gpt-6.5-` generation inherits astra's menu.
        assert!(!supports_extended_efforts("gpt-60-x"));
        assert!(!supports_extended_efforts("gpt-60"));
        assert!(!supports_extended_efforts("gpt-6.5-x"));
        // Generation 6.2 (2026-11-17) and its variants get max/ultra; a wider
        // `gpt-6.20` generation does not.
        assert!(supports_extended_efforts("gpt-6.2"));
        assert!(supports_extended_efforts("GPT-6.2-ASTRA"));
        assert!(!supports_extended_efforts("gpt-6.20"));
        assert!(!supports_extended_efforts("gpt-6.20-sol"));
        // Generation 6.3 (2026-12-11) likewise; `gpt-6.30` does not.
        assert!(supports_extended_efforts("gpt-6.3"));
        assert!(supports_extended_efforts("GPT-6.3-ASTRA"));
        assert!(!supports_extended_efforts("gpt-6.30"));
        assert!(!supports_extended_efforts("gpt-6.30-astra"));
        let effort = resolve_reasoning_effort(&json!({ "effort": "max" }), None, "gpt-5.60-sol");
        assert_eq!(
            effort.as_deref(),
            Some("xhigh"),
            "max clamps on the unknown 5.60 generation"
        );
        for unknown in ["gpt-60-x", "gpt-6.5-x"] {
            let effort = resolve_reasoning_effort(&json!({ "effort": "ultra" }), None, unknown);
            assert_eq!(
                effort.as_deref(),
                Some("xhigh"),
                "ultra clamps on {unknown} (not the gpt-6 generation)"
            );
        }
        // ...while astra keeps max unclamped, and its ultra lands as max.
        for (sent, wire) in [("max", "max"), ("ultra", "max")] {
            let effort = resolve_reasoning_effort(&json!({ "effort": sent }), None, "gpt-6-astra");
            assert_eq!(effort.as_deref(), Some(wire), "{sent} on astra");
        }
    }

    #[test]
    fn shape_default_omits_tier_and_effort() {
        // Unknown model id → pinned default; no tier/effort emitted.
        let body =
            json!({ "model": "unknown-model", "messages": [{"role":"user","content":"hi"}] });
        let (upstream, _) =
            translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
        assert_eq!(upstream["model"], CODEX_MODEL);
        assert!(
            upstream.get("service_tier").is_none(),
            "no tier when not fast"
        );
        assert_eq!(upstream["reasoning"], json!({"context": "all_turns"}));
    }

    #[test]
    fn shape_treats_blank_or_default_effort_as_unset() {
        let body = json!({ "model": "x", "messages": [{"role":"user","content":"hi"}] });
        for e in ["", "  ", "default", "DEFAULT"] {
            let shape = CodexShape {
                model: CODEX_MODEL.to_string(),
                client_model: None,
                fast: false,
                effort: Some(e.to_string()),
            };
            let (upstream, _) = translate_request_with(&body, "s", &shape).expect("translate");
            assert!(
                upstream["reasoning"].get("effort").is_none(),
                "effort {e:?} should be treated as unset"
            );
        }
    }

    #[test]
    fn translate_system_blocks_join_to_instructions() {
        let body = json!({
            "system": [
                {"type": "text", "text": "Line one."},
                {"type": "text", "text": "Line two."}
            ],
            "messages": [{"role": "user", "content": "x"}]
        });
        let (upstream, client_stream) = translate_request(&body, "s").expect("translate");
        assert!(!client_stream, "stream defaults to false");
        assert_eq!(upstream["instructions"], "Line one.\nLine two.");
    }

    /// A system-role message (the original P3 repro shape) must never become a
    /// `role:"system"` input item — codex 400s on it. It becomes a `developer`
    /// item at its own position, and `instructions` stays the top-level
    /// `system` alone (empty here).
    #[test]
    fn translate_system_role_message_becomes_developer_item_in_place() {
        let body = json!({
            "max_tokens": 40,
            "stream": true,
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "say OK"}
            ]
        });
        let (upstream, _) = translate_request(&body, "s").expect("translate");
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(input.len(), 2, "operator note, then the user turn");
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "be brief");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[1]["content"][0]["text"], "say OK");
        // No input item may carry role:"system" (the codex 400 trigger).
        for item in input {
            assert_ne!(
                item["role"], "system",
                "no input item may have role:\"system\""
            );
        }
        assert_eq!(upstream["instructions"], "");
    }

    /// The exact shape Claude Code emits via the mid-conversation system beta
    /// (`mid-conversation-system-2026-04-07`): user → assistant → system → user.
    /// This was the live 400 repro; it must translate with the system text as
    /// a `developer` item where it was sent, zero `role:"system"` items, and
    /// `instructions` untouched by it (the prompt-cache prefix stays put).
    #[test]
    fn translate_mid_conversation_system_message_stays_in_place() {
        let body = json!({
            "system": "You are helpful.",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [{"type": "text", "text": "hello"}]},
                {"role": "system", "content": "Terse mode enabled."},
                {"role": "user", "content": "say OK"}
            ]
        });
        let (upstream, _) = translate_request(&body, "s").expect("translate");
        let input = upstream["input"].as_array().expect("input");
        let roles: Vec<&str> = input
            .iter()
            .filter(|i| i["type"] == "message")
            .map(|i| i["role"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(roles, vec!["user", "assistant", "developer", "user"]);
        assert_eq!(input[2]["content"][0]["text"], "Terse mode enabled.");
        assert!(
            input.iter().all(|i| i["role"] != "system"),
            "no role:\"system\" input item may survive"
        );
        assert_eq!(upstream["instructions"], "You are helpful.");
    }

    /// Codex accepts `role:"developer"` (verified live: 200). A developer-role
    /// message passes through as a `developer` input item, not coerced to user
    /// and never to system.
    #[test]
    fn translate_developer_role_passes_through() {
        let body = json!({
            "messages": [
                {"role": "developer", "content": "be brief"},
                {"role": "user", "content": "say OK"}
            ]
        });
        let (upstream, _) = translate_request(&body, "s").expect("translate");
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "be brief");
        assert_eq!(input[1]["role"], "user");
    }

    /// An unrecognized role is now REFUSED instead of degrading to `user`.
    /// The old coercion silently rewrote who said something — a semantic
    /// change the client could not see — and the Anthropic API it emulates
    /// does not accept these roles either. (The original point of this test
    /// stands: the role never becomes `system`, the one role codex forbids.)
    #[test]
    fn translate_unknown_role_is_refused_not_rewritten() {
        let body = json!({
            "messages": [{"role": "tool", "content": "result text"}]
        });
        let err = translate_request(&body, "s").expect_err("unknown role");
        let ProviderError::InvalidRequest(message) = err else {
            panic!("expected InvalidRequest, got {err:?}");
        };
        assert!(message.starts_with("messages[0].role:"), "{message:?}");
    }

    /// A system-role message expressed as a content-block array (Anthropic's
    /// other system shape) joins its block text into ONE developer item.
    #[test]
    fn translate_system_role_message_with_block_content_joins_blocks() {
        let body = json!({
            "messages": [
                {"role": "system", "content": [
                    {"type": "text", "text": "Rule one."},
                    {"type": "text", "text": "Rule two."}
                ]},
                {"role": "user", "content": "go"}
            ]
        });
        let (upstream, _) = translate_request(&body, "s").expect("translate");
        assert_eq!(upstream["instructions"], "");
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["text"], "Rule one.\nRule two.");
        assert_eq!(input[1]["role"], "user");
    }

    #[test]
    fn translate_tool_use_and_tool_result_round() {
        let body = json!({
            "messages": [
                {"role": "user", "content": "weather?"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "checking"},
                    {"type": "tool_use", "id": "call_1", "name": "get_weather",
                     "input": {"city": "Seoul"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1",
                     "content": [{"type": "text", "text": "22C"}]}
                ]}
            ],
            "tools": [
                {"name": "get_weather", "description": "Get weather",
                 "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}}
            ],
            "tool_choice": {"type": "auto"}
        });
        let (upstream, _) = translate_request(&body, "s").expect("translate");
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(input.len(), 4, "user text, assistant text, call, output");
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["content"][0]["text"], "checking");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["name"], "get_weather");
        let args: Value =
            serde_json::from_str(input[2]["arguments"].as_str().expect("args string"))
                .expect("args json");
        assert_eq!(args["city"], "Seoul");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[3]["output"], "22C");

        let tools = upstream["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["name"], "get_weather");
        assert_eq!(tools[0]["description"], "Get weather");
        assert_eq!(tools[0]["strict"], false);
        assert_eq!(tools[0]["parameters"]["type"], "object");
        // `tool_choice` is no longer ignored: `auto` is forwarded as the
        // Responses string of the same name (compatibility spec R2).
        assert_eq!(upstream["tool_choice"], "auto");
    }

    /// The compatibility flip for the codex flavor: a VALID user image is
    /// converted (it was dropped), prior thinking is still omitted (neither
    /// endpoint can replay a foreign provider's reasoning), and an image the
    /// endpoint cannot take is an `InvalidRequest`, never a silent drop.
    /// Exhaustive cases live in `provider::responses_request::tests`.
    #[test]
    fn translate_keeps_images_omits_thinking_and_rejects_bad_images() {
        let body = json!({
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64",
                        "media_type": "image/png", "data": "aGVsbG8="}},
                    {"type": "text", "text": "what is this"}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                    {"type": "text", "text": "a cat"}
                ]}
            ]
        });
        let (upstream, _) = translate_request(&body, "s").expect("translate");
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(input.len(), 2, "one user item, one assistant item");
        assert_eq!(input[0]["content"][0]["type"], "input_image");
        assert_eq!(
            input[0]["content"][0]["image_url"],
            "data:image/png;base64,aGVsbG8="
        );
        assert_eq!(input[0]["content"][1]["text"], "what is this");
        assert_eq!(input[1]["content"][0]["text"], "a cat", "thinking omitted");

        // The pre-change fixture (no media_type, non-base64 data) is now a
        // typed client error instead of a vanished image.
        let broken = json!({"messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "data": "..."}},
        ]}]});
        assert!(matches!(
            translate_request(&broken, "s"),
            Err(ProviderError::InvalidRequest(_))
        ));
    }

    #[test]
    fn translated_turns_ask_for_what_the_native_client_asks_for() {
        let schema = json!({"type":"json_schema","schema":{"type":"object","properties":{}}});
        let every_turn = [
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-sol",
            "gpt-6-astra",
            "gpt-6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
        ]
        .map(|model| (model, Some("all_turns")));
        for (model, context) in every_turn.into_iter().chain([("gpt-5.5", None)]) {
            for config in [
                json!({}),
                json!({"format": schema}),
                json!({"effort": "high"}),
            ] {
                let body = json!({"model":model, "output_config":config,
                    "messages":[{"role":"user","content":"hi"}]});
                let (upstream, _) = translate_request(&body, "s").unwrap();
                assert_eq!(upstream["model"], model);
                assert_eq!(upstream["text"]["verbosity"], "low", "{model}");
                assert_eq!(
                    upstream["text"].get("format").is_some(),
                    config.get("format").is_some()
                );
                let mut reasoning = config.get("effort").map(|e| json!({"effort": e}));
                if let Some(context) = context {
                    reasoning.get_or_insert_with(|| json!({}))["context"] = json!(context);
                }
                assert_eq!(
                    upstream.get("reasoning"),
                    reasoning.as_ref(),
                    "{model} {config}"
                );
            }
        }
    }

    #[test]
    fn translate_rejects_missing_messages() {
        assert!(matches!(
            translate_request(&json!({"model": "m"}), "s"),
            Err(ProviderError::InvalidRequest(_))
        ));
    }

    #[test]
    fn build_request_sets_codex_headers() {
        let provider = CodexProvider::new("https://chatgpt.example/backend-api/codex");
        let body = json!({"stream": true, "messages": [{"role": "user", "content": "hi"}]});
        let (req, client_stream) = provider
            .build_request(body.to_string().as_bytes(), &codex_credential())
            .expect("build");
        assert!(client_stream);
        assert_eq!(req.method, Method::POST);
        assert_eq!(req.path, "/responses");
        assert_eq!(req.headers.get("authorization").unwrap(), "Bearer at-codex");
        assert_eq!(req.headers.get("chatgpt-account-id").unwrap(), "acct-1");
        assert_eq!(
            req.headers.get("openai-beta").unwrap(),
            "responses=experimental"
        );
        assert_eq!(req.headers.get("originator").unwrap(), "codex_cli_rs");
        assert_eq!(req.headers.get("accept").unwrap(), "text/event-stream");
        let session = req
            .headers
            .get("session-id")
            .and_then(|v| v.to_str().ok())
            .expect("session-id");
        assert_eq!(session.len(), 36, "uuid shape");
        let sent: Value = serde_json::from_slice(&req.body).expect("json");
        assert_eq!(sent["model"], CODEX_MODEL);
        assert_eq!(sent["prompt_cache_key"], session, "cache key = session id");
        assert_eq!(
            session,
            responses::prefix_cache_key(&sent),
            "both carry the prefix key of the translated body"
        );
    }

    #[test]
    fn native_and_translated_share_headers_but_not_history_or_tier_policy() {
        let p = CodexProvider::new("http://codex.invalid");
        let auth = codex_credential();
        let messages = br#"{"model":" GPT-5.5[1M] ","output_config":{"effort":"max"},
            "service_tier":"priority","messages":[{"role":"user","content":"go"}]}"#;
        let (translated, _) = p.build_request(messages, &auth).unwrap();
        let wire: Value = serde_json::from_slice(&translated.body).unwrap();
        assert!(wire.get("service_tier").is_none());
        let input = json!({
            "model":" GPT-5.5[1M] ", "service_tier":"priority", "max_output_tokens":10,
            "prompt_cache_key":wire["prompt_cache_key"], "reasoning":{"effort":"max","summary":"auto"},
            "input":[{"type":"reasoning","encrypted_content":"opaque"},{"type":"additional_tools","tools":[]}],
            "tools":[{"type":"custom","name":"edit"}]
        });
        let native = p.build_responses_request(&input, &auth).unwrap();
        assert_eq!(native.headers, translated.headers);
        let sent: Value = serde_json::from_slice(&native.body).unwrap();
        let expected = json!({
            "model":"gpt-5.5", "service_tier":"priority", "stream":true, "store":false,
            "prompt_cache_key":wire["prompt_cache_key"], "reasoning":{"effort":"xhigh","summary":"auto"},
            "input":input["input"], "tools":input["tools"]
        });
        assert_eq!(sent, expected);
    }

    #[test]
    fn native_session_header_falls_back_without_rewriting_the_callers_key() {
        let p = CodexProvider::new("http://codex.invalid");
        let fallback = p.session_id.as_str();
        let auth = codex_credential();
        for (mut input, expected) in [
            (json!({}), fallback),
            (json!({"prompt_cache_key":""}), fallback),
            (json!({"prompt_cache_key":"bad\r\nx: y"}), fallback),
            (json!({"prompt_cache_key":" clé "}), " clé "),
        ] {
            input["input"] = json!("go");
            let req = p.build_responses_request(&input, &auth).unwrap();
            let sent: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(sent.get("prompt_cache_key"), input.get("prompt_cache_key"));
            assert_eq!(req.headers["session-id"].as_bytes(), expected.as_bytes());
        }
    }

    #[test]
    fn malformed_credentials_fail_on_both_codex_paths() {
        let p = CodexProvider::new("http://codex.invalid");
        let mut auth = codex_credential();
        for (id, token) in [("a\rb", "ok"), ("ok", "c\nd")] {
            if let AccountCredential::Codex {
                account_id,
                access_token,
                ..
            } = &mut auth
            {
                *access_token = token.into();
                *account_id = id.into();
            }
            let translated = p.build_request(br#"{"messages":[]}"#, &auth);
            let native = p.build_responses_request(&json!({"input":"go"}), &auth);
            assert!(matches!(translated, Err(ProviderError::Auth(_))));
            assert!(matches!(native, Err(ProviderError::Auth(_))));
        }
    }

    /// #240: one key per shared PREFIX. Every turn of a conversation, and every
    /// other conversation with the same tool set (a subagent, a new session),
    /// sends the same `session-id` / `prompt_cache_key`, so they can reuse one
    /// cached prefix; another tool set gets another key.
    #[test]
    fn build_request_keys_the_cache_by_the_shared_prefix() {
        let provider = CodexProvider::new("https://chatgpt.example/backend-api/codex");
        let keys = |body: &Value| {
            let (req, _) = provider
                .build_request(body.to_string().as_bytes(), &codex_credential())
                .expect("build");
            let header = req.headers["session-id"]
                .to_str()
                .expect("ascii")
                .to_string();
            let sent: Value = serde_json::from_slice(&req.body).expect("json");
            assert_eq!(sent["prompt_cache_key"], header.as_str());
            header
        };
        let tools = json!([{"name": "read", "input_schema": {"type": "object"}}]);
        let turn1 = json!({"tools": tools, "system": "main", "messages": [
            {"role": "user", "content": "task one"},
        ]});
        let turn2 = json!({"tools": tools, "system": "main", "messages": [
            {"role": "user", "content": "task one"},
            {"role": "assistant", "content": "done"},
            {"role": "user", "content": "next"},
        ]});
        let subagent = json!({"tools": tools, "system": "a subagent", "messages": [
            {"role": "user", "content": "task two"},
        ]});
        let other_tools = json!({"tools": [{"name": "write", "input_schema": {"type": "object"}}],
                                 "system": "main", "messages": [
            {"role": "user", "content": "task one"},
        ]});
        let key = keys(&turn1);
        assert_eq!(keys(&turn2), key, "a later turn keeps the key");
        assert_eq!(keys(&subagent), key, "same tools: one shared route");
        assert_ne!(keys(&other_tools), key, "another tool set gets its own");
        assert_ne!(key, provider.session_id, "never the per-process id");
        // Spelled differently by the client, identical on the wire: one key.
        let bare = json!({"tools": [{"name": "read"}], "messages": [
            {"role": "user", "content": "x"},
        ]});
        let explicit = json!({"tools": [{"name": "read", "input_schema":
            {"type": "object", "properties": {}}, "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": "y"}]});
        assert_eq!(
            keys(&bare),
            keys(&explicit),
            "default schema, cache_control"
        );
        let string_system = json!({"system": "be terse", "messages": [
            {"role": "user", "content": "x"},
        ]});
        let block_system = json!({"system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=9.9.9;"},
            {"type": "text", "text": "be terse", "cache_control": {"type": "ephemeral"}},
        ], "messages": [{"role": "user", "content": "x"}]});
        assert_eq!(keys(&string_system), keys(&block_system), "system spelling");
    }

    /// #239: a reasoning item that carries `encrypted_content` comes back to a
    /// client that asked for thinking as ONE signed `thinking` block at the
    /// item's position (before the call it reasoned about) on the stream and
    /// in the aggregate alike. The announcement has a ciphertext of its own,
    /// which the backend cannot use later: the block carries the finished one.
    #[test]
    fn reasoning_comes_back_as_a_signed_thinking_block_before_its_call() {
        let events = [
            json!({"type": "response.created", "response": {"id": "r1", "model": "gpt-x"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "rs_1", "type": "reasoning", "summary": [],
                            "encrypted_content": "gAAAAA-announced"}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "rs_1", "type": "reasoning", "summary": [],
                            "encrypted_content": "gAAAAA-opaque"}}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                            "name": "now", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 1,
                   "item_id": "fc_1", "delta": "{}"}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                            "name": "now", "arguments": "{}"}}),
            json!({"type": "response.completed", "response": {"id": "r1", "status": "completed",
                   "usage": {"input_tokens": 10, "output_tokens": 5}}}),
        ];
        let converter = CodexSseConverter::with_model("gpt-x".to_string())
            .with_reasoning_replay(Some(ResponsesFlavor::Codex));
        let (converter, out) = run_converter_with(converter, &events);
        let signature = "llmux-rs1:codex:gAAAAA-opaque";
        let starts: Vec<&Value> = out
            .iter()
            .filter(|(t, _)| t == "content_block_start")
            .map(|(_, v)| v)
            .collect();
        assert_eq!(starts.len(), 2, "{out:?}");
        assert_eq!(starts[0]["index"], 0);
        assert_eq!(starts[0]["content_block"]["type"], "thinking");
        assert_eq!(starts[1]["index"], 1);
        assert_eq!(starts[1]["content_block"]["type"], "tool_use");
        let signatures: Vec<&Value> = out
            .iter()
            .filter(|(_, v)| v["delta"]["type"] == "signature_delta")
            .map(|(_, v)| v)
            .collect();
        assert_eq!(signatures.len(), 1, "once: {out:?}");
        assert_eq!(signatures[0]["index"], 0);
        assert_eq!(signatures[0]["delta"]["signature"], signature);
        let aggregate = converter.into_message_json().expect("aggregate");
        assert_eq!(
            aggregate["content"][0],
            json!({"type": "thinking", "thinking": "", "signature": signature})
        );
        assert_eq!(aggregate["content"][1]["type"], "tool_use");
        assert_eq!(aggregate["stop_reason"], "tool_use");

        // A client that did not ask for thinking sees no thinking block.
        let (plain, out) = run_converter(&events);
        assert!(
            !out.iter()
                .any(|(_, v)| v["content_block"]["type"] == "thinking"),
            "{out:?}"
        );
        assert_eq!(
            plain.into_message_json().expect("aggregate")["content"][0]["type"],
            "tool_use"
        );
    }

    /// #239 review: the reasoning block keeps its place even when a later item
    /// is announced before the reasoning item finishes. The announcement
    /// reserves the place, the finished item fills it. Also the legacy shape
    /// with no item identity at all: queued at `done`, before the text that
    /// follows.
    #[test]
    fn reasoning_keeps_its_place_when_items_overlap_or_carry_no_identity() {
        let overlapping = [
            json!({"type": "response.created", "response": {"id": "r1"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "rs_1", "type": "reasoning", "encrypted_content": "announced"}}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                            "name": "now", "arguments": ""}}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                            "name": "now", "arguments": "{}"}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "rs_1", "type": "reasoning", "encrypted_content": "enc-1"}}),
            json!({"type": "response.completed", "response": {"id": "r1", "status": "completed"}}),
        ];
        let legacy = [
            json!({"type": "response.created", "response": {"id": "r2"}}),
            json!({"type": "response.output_item.done",
                   "item": {"type": "reasoning", "encrypted_content": "enc-2"}}),
            json!({"type": "response.output_text.delta", "delta": "hi"}),
            json!({"type": "response.completed", "response": {"id": "r2", "status": "completed"}}),
        ];
        for (events, signature, second) in [
            (&overlapping[..], "llmux-rs1:codex:enc-1", "tool_use"),
            (&legacy[..], "llmux-rs1:codex:enc-2", "text"),
        ] {
            let converter = CodexSseConverter::with_model("gpt-x".to_string())
                .with_reasoning_replay(Some(ResponsesFlavor::Codex));
            let (converter, out) = run_converter_with(converter, events);
            let starts: Vec<(&Value, &Value)> = out
                .iter()
                .filter(|(t, _)| t == "content_block_start")
                .map(|(_, v)| (&v["index"], &v["content_block"]["type"]))
                .collect();
            assert_eq!(
                starts,
                vec![(&json!(0), &json!("thinking")), (&json!(1), &json!(second))],
                "{out:?}"
            );
            let signatures = out
                .iter()
                .filter(|(_, v)| v["delta"]["type"] == "signature_delta")
                .count();
            assert_eq!(signatures, 1, "{out:?}");
            let aggregate = converter.into_message_json().expect("aggregate");
            assert_eq!(aggregate["content"][0]["signature"], signature);
            assert_eq!(aggregate["content"][1]["type"], second);
        }
    }

    /// #239 round trip: what the converter hands the client, sent back on the
    /// next turn, reaches the backend as the same `reasoning` item, in front
    /// of the call it belongs to.
    #[test]
    fn a_returned_thinking_block_replays_as_the_reasoning_item() {
        let next_turn = json!({"messages": [
            {"role": "user", "content": "what time is it?"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "",
                 "signature": "llmux-rs1:codex:gAAAAA-opaque"},
                {"type": "tool_use", "id": "call_1", "name": "now", "input": {}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "12:34"},
            ]},
        ]});
        let (upstream, _) = translate_request(&next_turn, "s").expect("translate");
        let input = upstream["input"].as_array().expect("input");
        assert_eq!(
            input[1],
            json!({"type": "reasoning", "summary": [], "encrypted_content": "gAAAAA-opaque"})
        );
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(upstream["include"][0], "reasoning.encrypted_content");
        let report = responses::validate_request(&next_turn, ResponsesFlavor::Codex, false)
            .expect("validate");
        assert!(
            !report.omitted_fields.contains(&"thinking"),
            "replayed, not omitted: {report:?}"
        );
    }

    #[test]
    fn build_request_refuses_non_codex_credentials() {
        let provider = CodexProvider::new("https://x");
        let err = provider
            .build_request(
                br#"{"messages":[]}"#,
                &AccountCredential::Apikey {
                    api_key: "sk".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(err, ProviderError::Auth(_)));
    }

    #[test]
    fn estimate_tokens_is_roughly_chars_over_four() {
        let body = json!({
            "system": "abcd",
            "messages": [{"role": "user", "content": "efghijkl"}]
        });
        // "user" (4) + content (8) + system (4) = 16 chars → 4 tokens.
        assert_eq!(estimate_input_tokens(&body), 4);
        assert_eq!(estimate_input_tokens(&json!({})), 1, "floor of 1");
    }

    // ---- SSE converter ----

    fn event(json: Value) -> String {
        format!(
            "event: {}\ndata: {json}",
            json["type"].as_str().unwrap_or("message")
        )
    }

    /// Feed a scripted sequence and split the emitted bytes back into
    /// `(event_type, data_json)` pairs for assertion.
    fn run_converter(events: &[Value]) -> (CodexSseConverter, Vec<(String, Value)>) {
        run_converter_with(CodexSseConverter::new(), events)
    }

    /// [`run_converter`] with a caller-configured converter.
    fn run_converter_with(
        mut converter: CodexSseConverter,
        events: &[Value],
    ) -> (CodexSseConverter, Vec<(String, Value)>) {
        let mut emitted = Vec::new();
        for e in events {
            emitted.extend_from_slice(&converter.on_event(&event(e.clone())));
        }
        emitted.extend_from_slice(&converter.on_end());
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
            assert!(!event_type.is_empty(), "every event needs an event: line");
            let value: Value = serde_json::from_str(&data).expect("data is json");
            assert_eq!(
                value["type"], event_type,
                "data.type must match the event line"
            );
            parsed.push((event_type, value));
        }
        (converter, parsed)
    }

    fn types(events: &[(String, Value)]) -> Vec<&str> {
        events.iter().map(|(t, _)| t.as_str()).collect()
    }

    #[test]
    fn first_content_delta_detection_skips_framing_and_counts_thinking() {
        // Perf telemetry v1 (trinity contract C1/C8, converter path): the
        // pump latches TTFT on the first converter OUTPUT that carries a
        // content_block_delta. Framing (`response.created` → message_start)
        // must NOT trigger it; a reasoning-summary delta (thinking) MUST —
        // thinking time belongs inside the post-delta window so the
        // numerator (output_tokens, thinking included) and denominator agree.
        let mut converter = CodexSseConverter::new();
        let framing = converter.on_event(&event(
            json!({"type": "response.created", "response": {"id": "resp_1"}}),
        ));
        assert!(
            !framing.is_empty(),
            "response.created emits message_start framing"
        );
        assert!(
            !crate::proxy::sse::contains_content_delta(&framing),
            "framing must not read as a content delta"
        );
        let thinking = converter.on_event(&event(
            json!({"type": "response.reasoning_summary_text.delta", "delta": "hm"}),
        ));
        assert!(
            crate::proxy::sse::contains_content_delta(&thinking),
            "thinking delta IS the first streamed output delta"
        );
    }

    #[test]
    fn text_only_stream_maps_to_anthropic_sequence() {
        let (converter, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "resp_1"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "Hel"}),
            json!({"type": "response.output_text.delta", "delta": "lo"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.completed",
                   "response": {"usage": {"input_tokens": 12, "output_tokens": 5}}}),
        ]);
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        let (_, start) = &events[0];
        assert_eq!(start["message"]["id"], "resp_1");
        assert_eq!(start["message"]["model"], CODEX_MODEL);
        let (_, block_start) = &events[1];
        assert_eq!(block_start["index"], 0);
        assert_eq!(block_start["content_block"]["type"], "text");
        assert_eq!(events[2].1["delta"]["text"], "Hel");
        assert_eq!(events[3].1["delta"]["text"], "lo");
        assert_eq!(events[4].1["index"], 0);
        let (_, message_delta) = &events[5];
        assert_eq!(message_delta["delta"]["stop_reason"], "end_turn");
        assert_eq!(message_delta["usage"]["input_tokens"], 12);
        assert_eq!(message_delta["usage"]["output_tokens"], 5);
        assert_eq!(
            converter.usage(),
            StreamUsage {
                input_tokens: Some(12),
                output_tokens: Some(5),
                // No cached_tokens key in the payload → unavailable, not zero.
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: None,
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            }
        );
    }

    #[test]
    fn cached_input_is_excluded_from_fresh_and_emitted_as_cache_read() {
        // OpenAI reports the cache-INCLUSIVE total in `input_tokens` with the
        // cached subset in `input_tokens_details.cached_tokens`. Record fresh =
        // total − cached (comparable to the Anthropic side, which counts
        // uncached input only) and surface the cached part as
        // `cache_read_input_tokens` so the client's context bar doesn't fill on
        // cache reads. Regression for the ~90× codex token inflation.
        let (converter, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "hi"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.completed", "response": {"usage": {
                "input_tokens": 200_000,
                "input_tokens_details": {"cached_tokens": 199_000},
                "output_tokens": 42
            }}}),
        ]);
        let (_, message_delta) = events.iter().find(|(t, _)| t == "message_delta").unwrap();
        assert_eq!(
            message_delta["usage"]["input_tokens"], 1_000,
            "fresh = 200000 - 199000"
        );
        assert_eq!(message_delta["usage"]["cache_read_input_tokens"], 199_000);
        assert_eq!(message_delta["usage"]["output_tokens"], 42);
        // Dashboard totals read converter.usage(): fresh only, cached surfaced.
        assert_eq!(
            converter.usage(),
            StreamUsage {
                input_tokens: Some(1_000),
                output_tokens: Some(42),
                cache_read_input_tokens: Some(199_000),
                cache_creation_input_tokens: None,
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: None,
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            }
        );
    }

    #[test]
    fn live_wire_cached_split_matches_openai_responses_sample() {
        // Verbatim shape from the codex `/responses` upstream: `input_tokens`
        // is the cache-INCLUSIVE total, with the cached (and write) subsets in
        // `input_tokens_details`. fresh = 292455 − 100864 = 191591, and the
        // cached part surfaces as `cache_read_input_tokens` so activity/cost
        // stop billing the whole prompt at the full input rate.
        let (converter, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "hi"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.completed", "response": {"usage": {
                "input_tokens": 292_455,
                "input_tokens_details": {"cache_write_tokens": 0, "cached_tokens": 100_864},
                "output_tokens": 77
            }}}),
        ]);
        let (_, message_delta) = events.iter().find(|(t, _)| t == "message_delta").unwrap();
        assert_eq!(
            message_delta["usage"]["input_tokens"], 191_591,
            "fresh = 292455 - 100864"
        );
        assert_eq!(message_delta["usage"]["cache_read_input_tokens"], 100_864);
        assert_eq!(message_delta["usage"]["cache_creation_input_tokens"], 0);
        assert_eq!(message_delta["usage"]["output_tokens"], 77);
        assert_eq!(
            converter.usage(),
            StreamUsage {
                input_tokens: Some(191_591),
                output_tokens: Some(77),
                cache_read_input_tokens: Some(100_864),
                // `cache_write_tokens` was present (0) → explicit Some(0).
                cache_creation_input_tokens: Some(0),
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: None,
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            }
        );
    }

    #[test]
    fn the_12h_write_subset_reaches_the_booked_usage() {
        // GPT-5.6+ split the writes by TTL in
        // `input_tokens_details.cache_write_tokens_details` (Responses API
        // reference + prompt-caching guide, read 2026-11-11); the 12h part is
        // the extended-TTL subset priced at its own rate.
        let (converter, _) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.completed", "response": {"usage": {
                "input_tokens": 12_000,
                "input_tokens_details": {"cached_tokens": 4_000, "cache_write_tokens": 7_000,
                    "cache_write_tokens_details": {"ttl_30m_tokens": 3_000, "ttl_12h_tokens": 4_000}},
                "output_tokens": 10
            }}}),
        ]);
        let usage = converter.usage();
        assert_eq!(usage.input_tokens, Some(1_000));
        assert_eq!(usage.cache_creation_input_tokens, Some(7_000));
        assert_eq!(usage.cache_creation_extended, Some(4_000));
    }

    #[test]
    fn cache_writes_are_a_subset_of_input_not_fresh_input() {
        // OpenAI prompt caching (developers.openai.com/api/docs/guides/
        // prompt-caching, read 2026-11-11): `cached_tokens` and
        // `cache_write_tokens` are disjoint parts of `input_tokens`, so the
        // ordinary input is `input - cached - write` (12000 - 4000 - 7000).
        // Counting the writes as fresh input too would bill them twice.
        let (converter, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "hi"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.completed", "response": {"usage": {
                "input_tokens": 12_000,
                "input_tokens_details": {"cached_tokens": 4_000, "cache_write_tokens": 7_000},
                "output_tokens": 10
            }}}),
        ]);
        let (_, message_delta) = events.iter().find(|(t, _)| t == "message_delta").unwrap();
        assert_eq!(message_delta["usage"]["input_tokens"], 1_000);
        assert_eq!(message_delta["usage"]["cache_read_input_tokens"], 4_000);
        assert_eq!(message_delta["usage"]["cache_creation_input_tokens"], 7_000);
        assert_eq!(
            converter.usage(),
            StreamUsage {
                input_tokens: Some(1_000),
                output_tokens: Some(10),
                cache_read_input_tokens: Some(4_000),
                cache_creation_input_tokens: Some(7_000),
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: None,
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            }
        );
    }

    #[test]
    fn cached_greater_than_total_clamps_to_total() {
        // Defensive: a malformed payload where cached exceeds the reported
        // total must not underflow fresh input or surface a cache read larger
        // than the tokens received. fresh clamps to 0, cache_read to the total.
        let (converter, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "hi"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.completed", "response": {"usage": {
                "input_tokens": 100,
                "input_tokens_details": {"cached_tokens": 150},
                "output_tokens": 3
            }}}),
        ]);
        let (_, message_delta) = events.iter().find(|(t, _)| t == "message_delta").unwrap();
        assert_eq!(message_delta["usage"]["input_tokens"], 0);
        assert_eq!(message_delta["usage"]["cache_read_input_tokens"], 100);
        assert_eq!(
            converter.usage(),
            StreamUsage {
                input_tokens: Some(0),
                output_tokens: Some(3),
                cache_read_input_tokens: Some(100),
                cache_creation_input_tokens: None,
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: None,
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            }
        );
    }

    #[test]
    fn explicit_zero_cached_keeps_full_input_and_some_zero_cache_read() {
        // cached_tokens=0 with no write field: fresh == total, cache_read is an
        // explicit Some(0) (reported, not unavailable), cache_creation absent.
        let (converter, _events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "hi"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.completed", "response": {"usage": {
                "input_tokens": 500,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 9
            }}}),
        ]);
        assert_eq!(
            converter.usage(),
            StreamUsage {
                input_tokens: Some(500),
                output_tokens: Some(9),
                cache_read_input_tokens: Some(0),
                cache_creation_input_tokens: None,
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: None,
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            }
        );
    }

    #[test]
    fn tool_call_stream_emits_tool_use_block_and_stop_reason() {
        let (_, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "resp_2"}}),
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
                            "name": "get_weather", "arguments": "{\"city\":\"Seoul\"}"}}),
            json!({"type": "response.completed",
                   "response": {"usage": {"input_tokens": 30, "output_tokens": 9}}}),
        ]);
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start", // text
                "content_block_delta",
                "content_block_stop",
                "content_block_start", // tool_use
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        let (_, tool_start) = &events[4];
        assert_eq!(tool_start["index"], 1, "indexes sequence 0, 1");
        assert_eq!(tool_start["content_block"]["type"], "tool_use");
        assert_eq!(tool_start["content_block"]["id"], "call_9");
        assert_eq!(tool_start["content_block"]["name"], "get_weather");
        assert_eq!(events[5].1["delta"]["type"], "input_json_delta");
        assert_eq!(events[5].1["delta"]["partial_json"], "{\"city\":");
        assert_eq!(events[6].1["delta"]["partial_json"], "\"Seoul\"}");
        assert_eq!(events[7].1["index"], 1);
        assert_eq!(events[8].1["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn tool_arguments_only_at_item_done_still_emit_one_delta() {
        let (_, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "function_call", "call_id": "c1", "name": "f"}}),
            json!({"type": "response.output_item.done",
                   "item": {"type": "function_call", "call_id": "c1", "name": "f",
                            "arguments": "{\"a\":1}"}}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 1}}}),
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
            ]
        );
        assert_eq!(events[2].1["delta"]["partial_json"], "{\"a\":1}");
    }

    #[test]
    fn reasoning_deltas_open_and_close_a_thinking_block() {
        let (_, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.reasoning_summary_text.delta", "delta": "let me think"}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "answer"}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 2, "output_tokens": 2}}}),
        ]);
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start", // thinking (index 0)
                "content_block_delta",
                "content_block_stop",  // thinking closed when text starts
                "content_block_start", // text (index 1)
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[1].1["content_block"]["type"], "thinking");
        assert_eq!(events[1].1["index"], 0);
        assert_eq!(events[2].1["delta"]["type"], "thinking_delta");
        assert_eq!(events[2].1["delta"]["thinking"], "let me think");
        assert_eq!(events[4].1["content_block"]["type"], "text");
        assert_eq!(events[4].1["index"], 1);
    }

    #[test]
    fn upstream_error_event_maps_to_anthropic_error_and_terminates() {
        let (converter, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "error", "message": "quota exceeded"}),
            // Anything after the error must be swallowed.
            json!({"type": "response.output_text.delta", "delta": "x"}),
        ]);
        assert_eq!(types(&events), vec!["message_start", "error"]);
        assert_eq!(events[1].1["error"]["type"], "api_error");
        assert_eq!(events[1].1["error"]["message"], "quota exceeded");
        assert_eq!(converter.error_message(), Some("quota exceeded"));
    }

    #[test]
    fn response_failed_maps_to_error() {
        let (_, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.failed",
                   "response": {"error": {"message": "server melted"}}}),
        ]);
        assert_eq!(types(&events), vec!["message_start", "error"]);
        assert_eq!(events[1].1["error"]["message"], "server melted");
    }

    #[test]
    fn truncated_stream_emits_error_on_end() {
        let (_, events) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.output_text.delta", "delta": "hal"}),
        ]);
        let kinds = types(&events);
        assert_eq!(
            kinds.last(),
            Some(&"error"),
            "missing response.completed must not look like a clean end: {kinds:?}"
        );
    }

    #[test]
    fn aggregate_builds_non_streaming_message_json() {
        let (converter, _) = run_converter(&[
            json!({"type": "response.created", "response": {"id": "resp_agg"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "The answer "}),
            json!({"type": "response.output_text.delta", "delta": "is 42."}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.output_item.added",
                   "item": {"type": "function_call", "call_id": "c2", "name": "save"}}),
            json!({"type": "response.function_call_arguments.delta", "delta": "{\"v\":42}"}),
            json!({"type": "response.output_item.done", "item": {"type": "function_call"}}),
            json!({"type": "response.completed",
                   "response": {"usage": {"input_tokens": 7, "output_tokens": 3}}}),
        ]);
        let message = converter.into_message_json().expect("message");
        assert_eq!(message["id"], "resp_agg");
        assert_eq!(message["model"], CODEX_MODEL);
        assert_eq!(message["stop_reason"], "tool_use");
        assert_eq!(message["content"][0]["type"], "text");
        assert_eq!(message["content"][0]["text"], "The answer is 42.");
        assert_eq!(message["content"][1]["type"], "tool_use");
        assert_eq!(message["content"][1]["id"], "c2");
        assert_eq!(message["content"][1]["name"], "save");
        assert_eq!(message["content"][1]["input"]["v"], 42);
        assert_eq!(message["usage"]["input_tokens"], 7);
        assert_eq!(message["usage"]["output_tokens"], 3);
    }

    #[test]
    fn aggregate_of_failed_stream_is_none() {
        let (converter, _) = run_converter(&[json!({"type": "error", "message": "nope"})]);
        assert!(converter.into_message_json().is_none());
    }

    /// Like [`run_converter`] but drives a caller-supplied converter, so a
    /// `client_model` override can be exercised through the same stream path.
    fn drive_converter(
        mut converter: CodexSseConverter,
        events: &[Value],
    ) -> (CodexSseConverter, Vec<(String, Value)>) {
        let mut emitted = Vec::new();
        for e in events {
            emitted.extend_from_slice(&converter.on_event(&event(e.clone())));
        }
        emitted.extend_from_slice(&converter.on_end());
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
                }
            }
            let value: Value = serde_json::from_str(&data).expect("data is json");
            parsed.push((event_type, value));
        }
        (converter, parsed)
    }

    /// A minimal text-only stream ending in `response.completed`, enough to
    /// emit a `message_start` and build the non-stream aggregate.
    fn minimal_completed_stream() -> Vec<Value> {
        vec![
            json!({"type": "response.created", "response": {"id": "resp_cm"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "delta": "hi"}),
            json!({"type": "response.output_item.done", "item": {"type": "message"}}),
            json!({"type": "response.completed",
                   "response": {"usage": {"input_tokens": 9, "output_tokens": 2}}}),
        ]
    }

    #[test]
    fn client_model_override_restamps_the_response_model() {
        // client_model = Some(...) must rewrite BOTH client-facing stamps: the
        // streamed message_start and the non-stream aggregate.
        let converter = CodexSseConverter::with_model("gpt-5.5".to_string())
            .with_client_model(Some("claude-opus-4-8".to_string()));
        let (converter, events) = drive_converter(converter, &minimal_completed_stream());

        let (_, start) = events
            .iter()
            .find(|(t, _)| t == "message_start")
            .expect("message_start emitted");
        assert_eq!(
            start["message"]["model"], "claude-opus-4-8",
            "streamed message_start must carry the client_model override"
        );

        let message = converter.into_message_json().expect("message");
        assert_eq!(
            message["model"], "claude-opus-4-8",
            "non-stream aggregate must carry the client_model override"
        );
    }

    #[test]
    fn client_model_none_keeps_real_model() {
        // Default (no override) → both stamps report the real codex model.
        let converter = CodexSseConverter::with_model("gpt-5.5".to_string());
        let (converter, events) = drive_converter(converter, &minimal_completed_stream());

        let (_, start) = events
            .iter()
            .find(|(t, _)| t == "message_start")
            .expect("message_start emitted");
        assert_eq!(
            start["message"]["model"], "gpt-5.5",
            "with no override, message_start reports the real codex model"
        );

        let message = converter.into_message_json().expect("message");
        assert_eq!(message["model"], "gpt-5.5");
    }

    #[test]
    fn client_model_override_does_not_change_the_provider_real_model() {
        // The override is a RESPONSE-STAMP concern only. Routing, the dashboard
        // (RequestRouted), the trace log, and the scheduler all read
        // `CodexProvider::model()`, which must stay the real upstream model so
        // a codex session is still attributed to codex — never to the spoofed
        // claude name. This guards that the client_model knob can't leak into
        // the provider's reported model.
        let shape = CodexShape {
            model: "gpt-5.5".to_string(),
            client_model: Some("claude-opus-4-8".to_string()),
            fast: false,
            effort: None,
        };
        let provider = CodexProvider::with_shape("http://unused", shape);
        assert_eq!(
            provider.model(),
            "gpt-5.5",
            "provider.model() (routing/dashboard/trace source) must be the REAL model"
        );
        // The converter it hands out, however, stamps the override client-side.
        let (_, events) = drive_converter(provider.converter(), &minimal_completed_stream());
        let (_, start) = events
            .iter()
            .find(|(t, _)| t == "message_start")
            .expect("message_start emitted");
        assert_eq!(start["message"]["model"], "claude-opus-4-8");
    }

    #[test]
    fn live_captured_sequence_maps_to_clean_anthropic_stream() {
        // Event shapes from the 2026-06-12 live chatgpt.com smoke capture:
        // a reasoning item with encrypted_content and an EMPTY summary (no
        // reasoning_summary_text.delta ever fires), a message item tagged
        // phase:"final_answer", obfuscation fields on every text delta, and
        // the in_progress / content_part.* / output_text.done bookkeeping
        // events Phase C's scripted tests never exercised. None of the
        // ignorable events may produce malformed or stray blocks.
        let (converter, events) = run_converter(&[
            json!({"type": "response.created",
                   "response": {"id": "resp_live", "object": "response",
                                "status": "in_progress", "model": "gpt-5.5",
                                "output": [], "usage": null}}),
            json!({"type": "response.in_progress",
                   "response": {"id": "resp_live", "status": "in_progress"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"id": "rs_live_1", "type": "reasoning",
                            "encrypted_content": "gAAAAA-opaque", "summary": []}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"id": "rs_live_1", "type": "reasoning",
                            "encrypted_content": "gAAAAA-opaque", "summary": []}}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"id": "msg_live_1", "type": "message",
                            "status": "in_progress", "content": [],
                            "phase": "final_answer", "role": "assistant"}}),
            json!({"type": "response.content_part.added", "content_index": 0,
                   "item_id": "msg_live_1", "output_index": 1,
                   "part": {"type": "output_text", "annotations": [],
                            "logprobs": [], "text": ""}}),
            json!({"type": "response.output_text.delta", "content_index": 0,
                   "delta": "O", "item_id": "msg_live_1", "logprobs": [],
                   "obfuscation": "ydFpcUg7ZI1oyX", "output_index": 1}),
            json!({"type": "response.output_text.delta", "content_index": 0,
                   "delta": "K", "item_id": "msg_live_1", "logprobs": [],
                   "obfuscation": "x91js", "output_index": 1}),
            json!({"type": "response.output_text.delta", "content_index": 0,
                   "delta": ", ", "item_id": "msg_live_1", "logprobs": [],
                   "obfuscation": "p2", "output_index": 1}),
            json!({"type": "response.output_text.delta", "content_index": 0,
                   "delta": "done", "item_id": "msg_live_1", "logprobs": [],
                   "obfuscation": "qq8", "output_index": 1}),
            json!({"type": "response.output_text.done", "content_index": 0,
                   "item_id": "msg_live_1", "logprobs": [], "output_index": 1,
                   "text": "OK, done"}),
            json!({"type": "response.content_part.done", "content_index": 0,
                   "item_id": "msg_live_1", "output_index": 1,
                   "part": {"type": "output_text", "annotations": [],
                            "logprobs": [], "text": "OK, done"}}),
            json!({"type": "response.output_item.done", "output_index": 1,
                   "item": {"id": "msg_live_1", "type": "message",
                            "status": "completed",
                            "content": [{"type": "output_text", "text": "OK, done"}],
                            "phase": "final_answer", "role": "assistant"}}),
            json!({"type": "response.completed",
                   "response": {"id": "resp_live", "status": "completed",
                                "usage": {"input_tokens": 8,
                                          "input_tokens_details": {"cached_tokens": 0},
                                          "output_tokens": 5,
                                          "total_tokens": 13}}}),
        ]);
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[0].1["message"]["id"], "resp_live");
        assert_eq!(events[1].1["content_block"]["type"], "text");
        assert_eq!(
            events[1].1["index"], 0,
            "reasoning item must not burn an index"
        );
        for (i, expected) in [(2, "O"), (3, "K"), (4, ", "), (5, "done")] {
            assert_eq!(events[i].1["delta"]["type"], "text_delta");
            assert_eq!(events[i].1["delta"]["text"], expected);
        }
        assert_eq!(events[7].1["delta"]["stop_reason"], "end_turn");
        assert_eq!(events[7].1["usage"]["input_tokens"], 8);
        assert_eq!(events[7].1["usage"]["output_tokens"], 5);
        assert!(converter.error_message().is_none());
        assert_eq!(
            converter.usage(),
            StreamUsage {
                input_tokens: Some(8),
                output_tokens: Some(5),
                // The live payload reports input_tokens_details.cached_tokens=0,
                // so cache-read is an explicit Some(0), not unavailable.
                cache_read_input_tokens: Some(0),
                cache_creation_input_tokens: None,
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: Some("gpt-5.5".into()),
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            }
        );
    }

    #[test]
    fn json_body_instead_of_sse_terminates_with_clean_error_event() {
        // The relay trusts every 2xx to be SSE; a plain JSON body yields
        // zero parseable events (the EventBuffer hands the whole document
        // over as one terminal remainder with no `data:` lines). The
        // converter must end the client stream with a clean Anthropic error
        // event — never silence, never garbage.
        let mut converter = CodexSseConverter::new();
        assert!(
            converter
                .on_event(r#"{"detail":"not an event stream"}"#)
                .is_empty(),
            "a non-SSE body produces no downstream events"
        );
        let out = converter.on_end();
        let text = String::from_utf8(out).expect("utf8");
        let chunks: Vec<&str> = text
            .split("\n\n")
            .filter(|c| !c.trim().is_empty())
            .collect();
        assert_eq!(chunks.len(), 1, "exactly one terminal event: {text:?}");
        assert!(chunks[0].starts_with("event: error\n"), "{text:?}");
        let data: Value = serde_json::from_str(
            chunks[0]
                .lines()
                .find_map(|l| l.strip_prefix("data: "))
                .expect("data line"),
        )
        .expect("valid json");
        assert_eq!(data["type"], "error");
        assert_eq!(data["error"]["type"], "api_error");
        assert_eq!(
            converter.error_message(),
            Some("codex upstream returned no SSE events")
        );
        // The non-streaming aggregate path must refuse to fabricate an
        // empty 200 message out of it.
        assert!(converter.into_message_json().is_none());
    }

    #[test]
    fn trailing_done_and_initial_noise_do_not_add_events() {
        let mut converter = CodexSseConverter::new();
        assert!(converter.on_event("data: {not json").is_empty());
        assert!(converter.on_event(": keepalive comment").is_empty());
        let end = converter.on_event(
            r#"data: {"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        );
        assert!(std::str::from_utf8(&end).unwrap().contains("message_stop"));
        assert!(converter.on_event("data: [DONE]").is_empty());
        assert!(converter.on_end().is_empty());
        assert!(converter.error_message().is_none());
    }

    // ---- persistent effort (#349) ----

    fn effort_body(model: &str, effort: &str) -> Value {
        json!({
            "model": model,
            "output_config": { "effort": effort },
            "messages": [{"role":"user","content":"hi"}],
        })
    }

    /// An agent turn: the same request with a tool, as Claude Code sends it.
    fn agent_body(model: &str, effort: &str) -> Value {
        let mut body = effort_body(model, effort);
        body["tools"] =
            json!([{"name":"Bash","description":"run","input_schema":{"type":"object"}}]);
        body
    }

    #[test]
    fn persistent_goes_on_the_wire_as_disabled_on_generation_6_3() {
        // openai/codex protocol/src/openai_models/reasoning_effort.rs: "Keep
        // 'persistent' in local settings; the Responses API calls it
        // 'disabled'". Generation 6.3 (gpt-6.3-astra, models.json @ 219674a)
        // is the first to list it. The activity log keeps llmux's own word.
        for model in ["gpt-6.3-astra", "gpt-6.3-astra[1m]", "gpt-6.3", "astra"] {
            let body = effort_body(model, "persistent");
            let (upstream, _) =
                translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
            assert_eq!(upstream["reasoning"]["effort"], "disabled", "{model}");
            let (served, effort, _) = effective_request_meta(&body, &CodexShape::default());
            assert_eq!(served, "gpt-6.3-astra", "{model}");
            assert_eq!(effort.as_deref(), Some("persistent"), "{model}");
        }
    }

    #[test]
    fn the_codex_wire_spelling_disabled_is_read_as_persistent() {
        // A native Codex client already translated its pick to `disabled`.
        let body = effort_body("gpt-6.3-astra", "Disabled");
        let (upstream, _) =
            translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "disabled");
        let (_, effort, _) = effective_request_meta(&body, &CodexShape::default());
        assert_eq!(effort.as_deref(), Some("persistent"));
    }

    #[test]
    fn persistent_runs_as_the_strongest_level_where_the_model_has_no_persistent_mode() {
        // Like `ultra`: a model without the mode runs its strongest level —
        // `max` on the extended-effort generations, `xhigh` on older ones.
        // `disabled` never reaches a model that would read it as "no reasoning".
        for (model, wire) in [
            ("gpt-6.2-astra", "max"),
            ("gpt-6.2-sol[1m]", "max"),
            ("gpt-6-luna", "max"),
            ("gpt-5.6-sol", "max"),
            ("gpt-5.5", "xhigh"),
            ("gpt-6.30-astra", "max"),
        ] {
            let body = effort_body(model, "persistent");
            let (upstream, _) =
                translate_request_with(&body, "s", &CodexShape::default()).expect("translate");
            assert_eq!(upstream["reasoning"]["effort"], wire, "{model}");
        }
    }

    #[test]
    fn a_configured_persistent_effort_follows_the_same_mapping() {
        let pinned = CodexShape {
            effort: Some("persistent".to_string()),
            ..CodexShape::default()
        };
        let on_63 = effort_body("gpt-6.3-astra", "low");
        let (upstream, _) = translate_request_with(&on_63, "s", &pinned).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "disabled");
        let on_62 = effort_body("gpt-6.2-astra", "low");
        let (upstream, _) = translate_request_with(&on_62, "s", &pinned).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "max");
    }

    #[test]
    fn effort_header_sets_the_request_effort_for_clients_that_cannot_send_it() {
        // Claude Code takes only low..max for --effort; a client that wants
        // `persistent` names it in `x-llmux-effort` (ANTHROPIC_CUSTOM_HEADERS).
        let mut headers = HeaderMap::new();
        headers.insert(EFFORT_HEADER, HeaderValue::from_static("persistent"));
        let body = effort_body("gpt-6.3-astra[1m]", "max");
        let bytes = body.to_string();
        let with = apply_effort_header(bytes.as_bytes(), &headers);
        let rewritten: Value = serde_json::from_slice(&with).expect("json");
        assert_eq!(rewritten["output_config"]["effort"], "persistent");
        let (upstream, _) =
            translate_request_with(&rewritten, "s", &CodexShape::default()).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "disabled");
        // Everything else in the body is untouched.
        assert_eq!(rewritten["messages"], body["messages"]);
        assert_eq!(rewritten["model"], body["model"]);
    }

    #[test]
    fn effort_header_is_ignored_when_absent_unknown_or_the_body_is_not_json() {
        let body = effort_body("gpt-6.3-astra", "high").to_string();
        let none = HeaderMap::new();
        assert_eq!(
            &*apply_effort_header(body.as_bytes(), &none),
            body.as_bytes()
        );
        let mut bogus = HeaderMap::new();
        bogus.insert(EFFORT_HEADER, HeaderValue::from_static("forever"));
        assert_eq!(
            &*apply_effort_header(body.as_bytes(), &bogus),
            body.as_bytes()
        );
        let mut ok = HeaderMap::new();
        ok.insert(EFFORT_HEADER, HeaderValue::from_static("persistent"));
        assert_eq!(
            &*apply_effort_header(b"not json", &ok),
            b"not json".as_slice()
        );
    }

    #[test]
    fn configured_effort_still_wins_over_the_header() {
        let mut headers = HeaderMap::new();
        headers.insert(EFFORT_HEADER, HeaderValue::from_static("persistent"));
        let body = effort_body("gpt-6.3-astra", "low").to_string();
        let rewritten: Value =
            serde_json::from_slice(&apply_effort_header(body.as_bytes(), &headers)).expect("json");
        let pinned = CodexShape {
            effort: Some("high".to_string()),
            ..CodexShape::default()
        };
        let (upstream, _) = translate_request_with(&rewritten, "s", &pinned).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "high");
    }

    #[test]
    fn native_responses_request_sends_persistent_as_disabled() {
        let provider = CodexProvider::new("https://chatgpt.com/backend-api/codex");
        for effort in ["persistent", "disabled"] {
            let input = json!({
                "model": "gpt-6.3-astra",
                "input": "hi",
                "reasoning": { "effort": effort },
            });
            let request = provider
                .build_responses_request(&input, &codex_credential())
                .expect("build");
            let body: Value = serde_json::from_slice(&request.body).expect("json");
            assert_eq!(body["reasoning"]["effort"], "disabled", "{effort}");
        }
    }

    // ---- persistent turn instructions (#349) ----

    fn developer_texts(upstream: &Value) -> Vec<String> {
        upstream["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["role"] == "developer")
            .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
            .filter_map(|part| part["text"].as_str().map(str::to_string))
            .collect()
    }

    // 2026-12-14 09:20:00 UTC and 13:00:00 UTC.
    const DEC_14_0920: u64 = 1_797_240_000;
    const DEC_14_1300: u64 = 1_797_253_200;

    #[test]
    fn persistent_deadline_is_24h_after_the_current_12h_window() {
        // Codex renews a 24 h deadline every 12 h of a turn; a stateless proxy
        // anchors it to the 12 h UTC window instead, so it stays between 12 h
        // and 24 h away and the text changes only twice a day.
        assert_eq!(persistent_deadline(DEC_14_0920), "2026-12-15 00:00:00 UTC");
        assert_eq!(persistent_deadline(DEC_14_1300), "2026-12-15 12:00:00 UTC");
    }

    #[test]
    fn a_persistent_turn_carries_the_codex_budget_instructions_last() {
        let body = agent_body("gpt-6.3-astra[1m]", "persistent");
        let (upstream, _) = translate_request_at(&body, "s", &CodexShape::default(), DEC_14_0920)
            .expect("translate");
        let last = upstream["input"]
            .as_array()
            .and_then(|a| a.last())
            .expect("input");
        // A well-formed Responses input item: a developer message of input_text.
        assert_eq!(last["type"], "message");
        assert_eq!(last["role"], "developer");
        assert_eq!(last["content"][0]["type"], "input_text");
        let text = last["content"][0]["text"]
            .as_str()
            .expect("text")
            .to_string();
        assert_eq!(developer_texts(&upstream).len(), 1);
        assert!(text.starts_with("<developer_instructions>"), "{text}");
        assert!(text.contains("Be extremely persistent."), "{text}");
        assert!(text.contains("keep going"), "{text}");
        assert!(
            text.ends_with(
                "</developer_instructions>\n\nThe task deadline is 2026-12-15 00:00:00 UTC."
            ),
            "{text}"
        );
        // A Claude Code client has no Codex clock tool.
        assert!(!text.contains("clock.curr_time"), "{text}");
    }

    #[test]
    fn other_efforts_and_models_without_the_mode_get_no_persistent_instructions() {
        for (model, effort) in [
            ("gpt-6.3-astra", "max"),
            ("gpt-6.3-astra", "ultra"),
            ("gpt-6.2-astra", "persistent"),
            ("gpt-5.6-sol", "persistent"),
        ] {
            let body = agent_body(model, effort);
            let (upstream, _) =
                translate_request_at(&body, "s", &CodexShape::default(), DEC_14_0920)
                    .expect("translate");
            assert!(developer_texts(&upstream).is_empty(), "{model} {effort}");
        }
    }

    #[test]
    fn a_native_codex_request_is_not_given_a_second_copy_of_the_instructions() {
        // The Codex client writes its own persistent instructions; the native
        // Responses path forwards the client's input as sent.
        let provider = CodexProvider::with_shape(
            "https://chatgpt.com/backend-api/codex",
            CodexShape {
                effort: Some("persistent".into()),
                ..CodexShape::default()
            },
        );
        let input = json!({ "model": "gpt-6.3-astra", "input": "hi" });
        let request = provider
            .build_responses_request(&input, &codex_credential())
            .expect("build");
        let body: Value = serde_json::from_slice(&request.body).expect("json");
        assert_eq!(body["reasoning"]["effort"], "disabled");
        assert!(developer_texts(&body).is_empty());
        // A client that already sent its own budget instructions keeps exactly them.
        let own = json!([
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"<developer_instructions>client budget</developer_instructions>"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
        ]);
        let input = json!({ "model": "gpt-6.3-astra", "input": own.clone(), "reasoning": {"effort": "disabled"} });
        let request = provider
            .build_responses_request(&input, &codex_credential())
            .expect("build");
        let body: Value = serde_json::from_slice(&request.body).expect("json");
        assert_eq!(body["input"], own);
    }

    #[test]
    fn persistent_instructions_keep_the_conversation_and_add_one_item() {
        let plain = agent_body("gpt-6.3-astra", "max");
        let persistent = agent_body("gpt-6.3-astra", "persistent");
        let (a, _) = translate_request_at(&plain, "s", &CodexShape::default(), DEC_14_0920)
            .expect("translate");
        let (b, _) = translate_request_at(&persistent, "s", &CodexShape::default(), DEC_14_0920)
            .expect("translate");
        let a = a["input"].as_array().expect("input").clone();
        let b = b["input"].as_array().expect("input").clone();
        assert_eq!(b.len(), a.len() + 1);
        assert_eq!(&b[..a.len()], &a[..]);
    }

    #[test]
    fn a_tool_less_persistent_request_gets_no_turn_instructions() {
        // Compaction, a summary or a title is one generation, even when the
        // operator configured persistent for every codex request.
        let pinned = CodexShape {
            effort: Some("persistent".into()),
            ..CodexShape::default()
        };
        let body = effort_body("gpt-6.3-astra", "low");
        let (upstream, _) =
            translate_request_at(&body, "s", &pinned, DEC_14_0920).expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "disabled");
        assert!(developer_texts(&upstream).is_empty());
    }

    #[test]
    fn native_disabled_on_a_model_without_the_mode_runs_its_strongest_level() {
        let provider = CodexProvider::new("https://chatgpt.com/backend-api/codex");
        for (model, wire) in [("gpt-6.2-astra", "max"), ("gpt-5.5", "xhigh")] {
            let input =
                json!({ "model": model, "input": "hi", "reasoning": {"effort": "disabled"} });
            let request = provider
                .build_responses_request(&input, &codex_credential())
                .expect("build");
            let body: Value = serde_json::from_slice(&request.body).expect("json");
            assert_eq!(body["reasoning"]["effort"], wire, "{model}");
        }
    }

    #[test]
    fn tool_choice_none_is_not_an_agent_turn() {
        // Tools kept but calls switched off: a one-shot answer gets the effort,
        // not the 24-hour instructions.
        let mut body = agent_body("gpt-6.3-astra", "persistent");
        body["tool_choice"] = json!({"type": "none"});
        let (upstream, _) = translate_request_at(&body, "s", &CodexShape::default(), DEC_14_0920)
            .expect("translate");
        assert_eq!(upstream["reasoning"]["effort"], "disabled");
        assert!(developer_texts(&upstream).is_empty());
    }
}
