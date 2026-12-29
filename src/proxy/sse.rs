//! SSE passthrough: stream upstream `text/event-stream` bodies to the client
//! with backpressure and client-disconnect detection, while extracting usage
//! from `message_start` / `message_delta` events for stats (FR1).
//!
//! Porting pitfall: events fragment across chunks — buffer to event boundary
//! (a blank line: `\n\n`, or its CRLF / lone-CR forms) before parsing; never
//! assume one chunk == one event.
//!
//! Byte-identity contract: the bytes sent to the client are the exact chunks
//! received from upstream — the [`EventBuffer`] only *observes* a copy for
//! usage stats and never rewrites the stream, so parse failures cannot
//! corrupt the relay.

use std::borrow::Cow;
use std::time::Duration;

use bytes::Bytes;
use tokio_stream::StreamExt as _;

use super::logging::error_chain;
use crate::tui::{SubUsage, TokenCounts};

/// Token usage extracted from a message stream. `input_tokens` is the FRESH
/// (non-cached) prompt count on both providers; the cached components are kept
/// separately and optionally — `None` means the upstream did not report that
/// field (rendered "—"), distinct from `Some(0)` (an explicit zero).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StreamUsage {
    /// Neither an absent counter nor a null counter is a measured zero.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    /// The extended-TTL subset of `cache_creation_input_tokens` (Anthropic
    /// 1h, OpenAI 12h writes; [`extended_cache_writes`]). `None` = no split
    /// reported. See [`TokenCounts::cache_creation_extended`].
    pub cache_creation_extended: Option<u64>,
    /// Anthropic `usage.server_tool_use.web_search_requests`
    /// ([`web_search_requests`]). `None` = not reported.
    pub web_search_requests: Option<u64>,
    /// Anthropic `usage.iterations` entries the four counters above do NOT
    /// include, each billed at its own model's rates
    /// ([`uncounted_iterations_with_speeds`]). Empty for every other upstream.
    pub sub_usage: Vec<SubUsage>,
    /// Book the top-level counters under this model instead of the request's
    /// resolved id: an Anthropic fallback or a recognized Codex/Grok response id.
    pub served_model: Option<String>,
    /// The response is an Anthropic refusal Anthropic does not bill (#283):
    /// `stop_reason: "refusal"` before any output (no output tokens) with a
    /// `stop_details.category` outside [`BILLED_REFUSAL_CATEGORIES`]
    /// ([`unbilled_refusal`]). Its tokens are still recorded; the request is
    /// priced at 0 ([`crate::pricing::PriceClass::UNBILLED`]).
    pub unbilled_refusal: bool,
    /// The tier the response says served the request, when it says so:
    /// Anthropic `usage.speed` (`"fast"` / `"standard"`). `None` = not
    /// reported, and always on the codex paths, whose backend does not
    /// report the served tier (it answers `service_tier: "default"` to a
    /// priority request); the requested tier is recorded then.
    pub served_fast: Option<bool>,
    /// Anthropic `usage.inference_geo` was `"us"` (US-only inference).
    pub us_inference: bool,
    /// How each of [`Self::sub_usage`]'s speed is known, index for index
    /// ([`SubSpeed`]); applied by [`Self::mark_sub_speeds`].
    pub sub_speeds: Vec<SubSpeed>,
}

/// How the speed (Claude fast mode) of one sub-usage is decided (#278).
/// "Each \[fallback\] entry names a `model` and can override ... `speed` for
/// that attempt only" (build-with-claude/refusals-and-fallback, read
/// 2026-11-12), so a sub-usage has its own speed:
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubSpeed {
    /// Its `usage.iterations` entry reported `speed` (`true` = fast).
    Reported(bool),
    /// A declined fallback attempt that reported none: it ran at the speed
    /// the request asked for that attempt ([`RequestedSpeed::attempt_fast`]).
    Declined,
    /// An advisor call that reported none: standard. The advisor is "a
    /// separate sub-inference billed at the advisor model's rates"
    /// (agents-and-tools/tool-use/advisor-tool, read 2026-11-12) and fast
    /// mode is requested for the request's own model only.
    Advisor,
    /// Any other entry (a compaction, an unknown type) that reported none:
    /// it ran inside the request on the request's model, at the request's
    /// served speed.
    Executor,
}

/// The Claude speed a request asked for (#278): its top-level `speed` and
/// each `fallbacks[]` entry's override. Read from the request body only when
/// it mentions `speed` at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestedSpeed {
    /// `speed: "fast"` on the request.
    pub fast: bool,
    /// `(model, fast)` of each fallback entry that overrides `speed`.
    pub fallbacks: Vec<(String, bool)>,
}

impl RequestedSpeed {
    /// Parse the speeds a Messages request body asks for.
    pub fn from_body(body: &[u8]) -> Self {
        if !body.windows(7).any(|w| w == b"\"speed\"") {
            return Self::default();
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
            return Self::default();
        };
        fn speed(v: &serde_json::Value) -> Option<&str> {
            v.get("speed").and_then(serde_json::Value::as_str)
        }
        Self {
            fast: speed(&value) == Some("fast"),
            fallbacks: value
                .get("fallbacks")
                .and_then(serde_json::Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| {
                            let model = entry.get("model")?.as_str()?;
                            Some((model.to_string(), speed(entry)? == "fast"))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// The speed a declined attempt on `model` ran at: its fallback entry's
    /// override when it has one, else the request's own `speed` (the
    /// requested model's attempt, or an entry that does not override it).
    pub fn attempt_fast(&self, model: Option<&str>) -> bool {
        let same = |a: &str, b: &str| {
            crate::tui::activity::normalize_model(a)
                .eq_ignore_ascii_case(&crate::tui::activity::normalize_model(b))
        };
        model
            .and_then(|model| {
                self.fallbacks
                    .iter()
                    .find(|(entry, _)| same(entry, model))
                    .map(|(_, fast)| *fast)
            })
            .unwrap_or(self.fast)
    }
}

impl StreamUsage {
    /// The first terminal may supply a more specific ID than creation. Only
    /// a known wire product on this provider can change the accounting key.
    pub(crate) fn observe_response_model(&mut self, provider: &str, response: &serde_json::Value) {
        let Some(model) = response["model"].as_str() else {
            return;
        };
        let model = model.trim().to_ascii_lowercase();
        let known = match provider {
            "codex" => {
                crate::provider::codex::known_model(&model)
                    && crate::pricing::exact_price(&model).is_some()
            }
            "grok" => crate::pricing::grok_price(&model).is_some(),
            _ => false,
        };
        if known {
            self.served_model = Some(model);
        }
    }

    /// Mark each sub-usage's speed on its price class (the proxy's mark the
    /// hub resolves, [`crate::pricing::classify_finished`]), per
    /// [`SubSpeed`]: its own reported speed, else the request's speed for
    /// that attempt, standard for an advisor call, the served top-level
    /// speed for anything else.
    pub fn mark_sub_speeds(&mut self, requested: &RequestedSpeed) {
        let served = self.served_fast.unwrap_or(requested.fast);
        for (sub, speed) in self.sub_usage.iter_mut().zip(&self.sub_speeds) {
            sub.price_class.fast = match speed {
                SubSpeed::Reported(fast) => *fast,
                SubSpeed::Declined => requested.attempt_fast(sub.model.as_deref()),
                SubSpeed::Advisor => false,
                SubSpeed::Executor => served,
            };
        }
    }

    /// Only a Messages client requires numeric totals. Intermediate Messages
    /// frames feed another adapter, which would treat a placeholder as measured.
    pub(crate) fn message_usage(&self, endpoint: crate::tui::Endpoint) -> serde_json::Value {
        let placeholder = (endpoint == crate::tui::Endpoint::Anthropic).then_some(0);
        let mut usage = serde_json::json!({});
        for (field, count) in [
            ("input_tokens", self.input_tokens.or(placeholder)),
            ("cache_read_input_tokens", self.cache_read_input_tokens),
            (
                "cache_creation_input_tokens",
                self.cache_creation_input_tokens,
            ),
            ("output_tokens", self.output_tokens.or(placeholder)),
        ] {
            if let Some(count) = count {
                usage[field] = count.into();
            }
        }
        if let Some(count) = self.web_search_requests {
            usage["server_tool_use"] = serde_json::json!({"web_search_requests": count});
        }
        usage
    }

    pub(crate) fn observe_gemini(
        &mut self,
        response: &serde_json::Value,
        raw: &mut Option<serde_json::Value>,
    ) {
        if let Some(usage) = response
            .get("usageMetadata")
            .filter(|u| self.update_gemini(u))
        {
            *raw = Some(usage.clone());
        }
    }

    /// Cloud Code sends cumulative snapshots. Keep the last measured one;
    /// proto3 can omit a zero cache counter, but an empty frame is not a quote.
    fn update_gemini(&mut self, usage: &serde_json::Value) -> bool {
        let count = |key: &str| usage[key].as_u64();
        let prompt = count("promptTokenCount");
        let candidates = count("candidatesTokenCount");
        let thoughts = count("thoughtsTokenCount");
        if prompt.is_none() && candidates.is_none() && thoughts.is_none() {
            return false;
        }
        let prompt = prompt.unwrap_or(0);
        let cached = count("cachedContentTokenCount").unwrap_or(0);
        if cached > prompt {
            tracing::warn!(
                provider = "gemini",
                cached_tokens = cached,
                prompt_tokens = prompt,
                "malformed upstream usage (cachedContentTokenCount > promptTokenCount); clamping"
            );
        }
        let cached = cached.min(prompt);
        *self = Self {
            input_tokens: Some(prompt - cached),
            output_tokens: Some(
                candidates
                    .unwrap_or(0)
                    .saturating_add(thoughts.unwrap_or(0)),
            ),
            cache_read_input_tokens: Some(cached),
            ..Default::default()
        };
        true
    }

    /// Accumulate another observation (saturating). For the optional cache
    /// counters the result is present iff at least one side reported a value.
    /// `sub_usage` / `served_model` are not per-event observations (the
    /// [`UsageObserver`] derives them once, at the end) and are left alone.
    pub fn add(&mut self, other: StreamUsage) {
        self.input_tokens = add_opt(self.input_tokens, other.input_tokens);
        self.output_tokens = add_opt(self.output_tokens, other.output_tokens);
        self.cache_read_input_tokens =
            add_opt(self.cache_read_input_tokens, other.cache_read_input_tokens);
        self.cache_creation_input_tokens = add_opt(
            self.cache_creation_input_tokens,
            other.cache_creation_input_tokens,
        );
        self.cache_creation_extended =
            add_opt(self.cache_creation_extended, other.cache_creation_extended);
        self.web_search_requests = add_opt(self.web_search_requests, other.web_search_requests);
        self.served_fast = other.served_fast.or(self.served_fast);
        self.us_inference |= other.us_inference;
    }
}

/// The served Claude speed of one usage object: `usage.speed` `"fast"` →
/// `Some(true)`, any other reported value (`"standard"`) → `Some(false)`,
/// absent → `None` ("The response `usage` object includes a `speed` field
/// that indicates which speed was used", build-with-claude/fast-mode, read
/// 2026-11-12).
pub fn served_speed(usage: &serde_json::Value) -> Option<bool> {
    usage
        .get("speed")
        .and_then(serde_json::Value::as_str)
        .map(|speed| speed == "fast")
}

/// Whether one usage object reports US-only inference: `usage.inference_geo`
/// `"us"` ("The response `usage` object includes an `inference_geo` field
/// indicating where inference ran", manage-claude/data-residency, read
/// 2026-11-12).
pub fn us_inference(usage: &serde_json::Value) -> bool {
    usage
        .get("inference_geo")
        .and_then(serde_json::Value::as_str)
        == Some("us")
}

/// Refusal categories Anthropic bills even when the refusal came before any
/// output: "a refusal that arrives before any output is billed when its
/// `stop_details.category` is `"bio"`, `"frontier_llm"`, or
/// `"reasoning_extraction"`" ("How refusals are billed",
/// https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback,
/// read 2026-11-11). A refusal that arrived mid-stream (it produced output)
/// is billed whatever its category.
pub const BILLED_REFUSAL_CATEGORIES: &[&str] = &["bio", "frontier_llm", "reasoning_extraction"];

/// Whether a response is an Anthropic refusal Anthropic does not bill (#283):
/// "a refusal that arrives before any output is billed when its
/// `stop_details.category` is `"bio"`, `"frontier_llm"`, or
/// `"reasoning_extraction"`. ... A refusal before any output in any other
/// category, or with a `null` category, is not billed" ("How refusals are
/// billed", build-with-claude/refusals-and-fallback, read 2026-11-11). Before
/// any output means no output tokens and, on a stream, no content delta
/// relayed; a refusal after output ("mid-stream") bills its input and the
/// output already streamed, like any request.
pub fn unbilled_refusal(
    stop_reason: Option<&str>,
    category: Option<&str>,
    output_tokens: Option<u64>,
    streamed_output: bool,
) -> bool {
    stop_reason == Some("refusal")
        && output_tokens == Some(0)
        && !streamed_output
        && !category.is_some_and(|c| BILLED_REFUSAL_CATEGORIES.contains(&c))
}

/// One Anthropic `fallback` content block — the hand-off from a model that
/// declined to the one that continues:
/// `{"type":"fallback","from":{"model":..},"to":{"model":..},"trigger":{"type":"refusal","category":..}}`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FallbackHop {
    pub from_model: Option<String>,
    pub to_model: Option<String>,
    /// The declining model's refusal category (`None` = null / absent).
    pub category: Option<String>,
}

impl FallbackHop {
    /// Parse one content block; `None` unless it is a `fallback` block.
    pub fn from_block(block: &serde_json::Value) -> Option<Self> {
        if block.get("type").and_then(serde_json::Value::as_str) != Some("fallback") {
            return None;
        }
        let text = |pointer: &str| {
            block
                .pointer(pointer)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        Some(Self {
            from_model: text("/from/model"),
            to_model: text("/to/model"),
            category: text("/trigger/category"),
        })
    }
}

fn iteration_kind(it: &serde_json::Value) -> &str {
    it.get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}

fn iteration_model(it: &serde_json::Value) -> Option<&str> {
    it.get("model").and_then(serde_json::Value::as_str)
}

/// The model that produced the returned message when a FALLBACK model served
/// the turn, else `None` (the requested model served it: attribution stays).
/// "The top-level `model` field reports the model that produced the returned
/// message" (build-with-claude/refusals-and-fallback, read 2026-11-11). A
/// fallback served when `usage.iterations` has a `fallback_message` entry or
/// a `fallback` block was seen. The model is read, in order, from that entry,
/// the last block's `to.model`, then `reported_model` (the JSON body's
/// `model`, or the stream's `message_start` model — which names the
/// REQUESTED model when the decline came mid-output, hence last).
pub fn fallback_served_model(
    usage: &serde_json::Value,
    hops: &[FallbackHop],
    reported_model: Option<&str>,
) -> Option<String> {
    let served = usage
        .get("iterations")
        .and_then(serde_json::Value::as_array)
        .and_then(|its| {
            its.iter()
                .rev()
                .find(|it| iteration_kind(it) == "fallback_message")
        });
    if served.is_none() && hops.is_empty() {
        return None;
    }
    served
        .and_then(iteration_model)
        .or_else(|| hops.last().and_then(|hop| hop.to_model.as_deref()))
        .or(reported_model)
        .map(str::to_string)
}

/// [`uncounted_iterations_with_speeds`] without the speeds.
#[cfg(test)]
pub fn uncounted_iterations(
    usage: &serde_json::Value,
    hops: &[FallbackHop],
) -> Option<Vec<SubUsage>> {
    uncounted_iterations_with_speeds(usage, hops)
        .map(|subs| subs.into_iter().map(|(sub, _)| sub).collect())
}

/// The Anthropic `usage.iterations` entries the top-level `usage` counters do
/// NOT include and Anthropic bills, as [`SubUsage`]s, each with how its speed is
/// decided ([`SubSpeed`]). `None` when `usage`
/// carries no `iterations` array (every non-Anthropic upstream, and requests
/// without an iterating feature).
///
/// Which entries the top level covers (all docs read 2026-11-11):
/// - Normally the `message` entries — the executor. `advisor_message`
///   ("Advisor tokens are not rolled into the top-level totals",
///   agents-and-tools/tool-use/advisor-tool), `compaction` ("The top-level
///   `input_tokens` and `output_tokens` do not include compaction iteration
///   usage", build-with-claude/compaction-threshold) and any type not known
///   today are extra, billed at their own model's rates.
/// - A response a fallback model served is the exception: "The top-level
///   `usage` counts describe only the attempt that produced the returned
///   message" — the `fallback_message` entry — while each declined attempt
///   is a `message` entry at its own model's rates
///   (build-with-claude/refusals-and-fallback). A declined attempt is billed
///   only when it streamed output, or when its refusal category (from the
///   `fallback` block in `hops` that names it) is in
///   [`BILLED_REFUSAL_CATEGORIES`]. A block is paired to an attempt by
///   model; a single unpaired attempt and a single unpaired block are paired
///   with each other. An attempt left without a category is booked only if it
///   produced output. A `message` entry naming the served model is that
///   model's own work and stays covered.
///
/// An entry with no `type` or with confirmed all-zero counters is skipped. The entry's
/// `model` is kept as reported; `None` means the request's own model.
pub fn uncounted_iterations_with_speeds(
    usage: &serde_json::Value,
    hops: &[FallbackHop],
) -> Option<Vec<(SubUsage, SubSpeed)>> {
    let iterations = usage.get("iterations")?.as_array()?;
    let served: Vec<Option<&str>> = iterations
        .iter()
        .filter(|it| iteration_kind(it) == "fallback_message")
        .map(iteration_model)
        .collect();
    let declined: Vec<usize> = iterations
        .iter()
        .enumerate()
        .filter(|(_, it)| {
            !served.is_empty()
                && iteration_kind(it) == "message"
                && !served.contains(&iteration_model(it))
        })
        .map(|(index, _)| index)
        .collect();
    // Pair each declined attempt with the `fallback` block that names it.
    let same_model = |a: &str, b: &str| {
        crate::tui::activity::normalize_model(a)
            .eq_ignore_ascii_case(&crate::tui::activity::normalize_model(b))
    };
    let mut category: std::collections::HashMap<usize, Option<&str>> =
        std::collections::HashMap::new();
    let mut used = vec![false; hops.len()];
    for &index in &declined {
        let Some(model) = iteration_model(&iterations[index]) else {
            continue;
        };
        if let Some(hop) = (0..hops.len()).find(|&h| {
            !used[h]
                && hops[h]
                    .from_model
                    .as_deref()
                    .is_some_and(|from| same_model(from, model))
        }) {
            used[hop] = true;
            category.insert(index, hops[hop].category.as_deref());
        }
    }
    let unpaired: Vec<usize> = declined
        .iter()
        .copied()
        .filter(|index| !category.contains_key(index))
        .collect();
    let unused: Vec<usize> = (0..hops.len()).filter(|&h| !used[h]).collect();
    if let ([index], [hop]) = (unpaired.as_slice(), unused.as_slice()) {
        category.insert(*index, hops[*hop].category.as_deref());
    }
    let billed = |index: usize| {
        let output = iterations[index]
            .get("output_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        output > 0
            || category
                .get(&index)
                .copied()
                .flatten()
                .is_some_and(|c| BILLED_REFUSAL_CATEGORIES.contains(&c))
    };
    let uncounted = iterations
        .iter()
        .enumerate()
        .filter(|(index, it)| match iteration_kind(it) {
            "" | "fallback_message" => false,
            "message" => declined.contains(index) && billed(*index),
            _ => true,
        })
        .map(|(_, it)| it)
        .map(|it| {
            let count = |key: &str| it.get(key).and_then(serde_json::Value::as_u64);
            let speed = match served_speed(it) {
                Some(fast) => SubSpeed::Reported(fast),
                None => match iteration_kind(it) {
                    "message" => SubSpeed::Declined,
                    "advisor_message" => SubSpeed::Advisor,
                    _ => SubSpeed::Executor,
                },
            };
            let sub = SubUsage {
                model: iteration_model(it).map(str::to_string),
                tokens: TokenCounts {
                    cache_read: count("cache_read_input_tokens"),
                    cache_creation: count("cache_creation_input_tokens"),
                    // Each entry carries its own `cache_creation` split
                    // (prompt-caching). Server-tool counts are request-level
                    // (`usage.server_tool_use`), so never read per entry.
                    cache_creation_extended: extended_cache_writes(
                        it,
                        count("cache_creation_input_tokens"),
                    ),
                    web_search_requests: None,
                    ..TokenCounts::measured(count("input_tokens"), count("output_tokens"))
                },
                price_class: crate::pricing::PriceClass::STANDARD,
            };
            (sub, speed)
        })
        .filter(|(sub, _)| sub.tokens.total() > 0 || !sub.tokens.missing.is_empty())
        .collect();
    Some(uncounted)
}

/// The extended-TTL subset of one usage object's cache writes (#278): the
/// Anthropic 1-hour writes (`cache_creation.ephemeral_1h_input_tokens`; "The
/// `cache_creation_input_tokens` field equals the sum of the values in the
/// `cache_creation` object", build-with-claude/prompt-caching) or the OpenAI
/// 12-hour writes (`input_tokens_details.cache_write_tokens_details.
/// ttl_12h_tokens`, which with `ttl_30m_tokens` sums to `cache_write_tokens`:
/// developers.openai.com/api/docs/guides/prompt-caching and the Responses API
/// reference), both read 2026-11-11. `total` is the request's cache-write
/// count; a split larger than it is malformed and clamped to it, and without
/// a total (never seen on the wire) there is nothing to be a subset of, so
/// `None`. `None` too when the object carries no split — those writes are
/// priced at the short-TTL rate.
pub fn extended_cache_writes(usage: &serde_json::Value, total: Option<u64>) -> Option<u64> {
    let split = extended_split(usage)?;
    total.map(|total| split.min(total))
}

/// The raw extended-TTL count of [`extended_cache_writes`], before the clamp.
fn extended_split(usage: &serde_json::Value) -> Option<u64> {
    usage
        .pointer("/cache_creation/ephemeral_1h_input_tokens")
        .or_else(|| {
            usage.pointer("/input_tokens_details/cache_write_tokens_details/ttl_12h_tokens")
        })
        .and_then(serde_json::Value::as_u64)
}

/// Anthropic server-side web searches one usage object reports
/// (`server_tool_use.web_search_requests`, platform.claude.com/docs/en/
/// about-claude/pricing "Web search tool", read 2026-11-11). Web fetches
/// (`web_fetch_requests`) are free on the same page and are not read.
pub fn web_search_requests(usage: &serde_json::Value) -> Option<u64> {
    usage
        .pointer("/server_tool_use/web_search_requests")
        .and_then(serde_json::Value::as_u64)
}

pub(crate) fn response_failed(response: &serde_json::Value) -> bool {
    response["status"] == "failed" || !response["error"].is_null()
}

/// Saturating add of two optional counters where `None` means "unavailable":
/// the sum is present iff at least one operand reported a value. Shared by the
/// stream-usage accumulator and the model-usage aggregation.
pub fn add_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Scan each byte once. Keep the original framing until delivery: observers
/// need normalized lines, but a native client needs the original bytes.
#[derive(Debug, Default)]
pub struct EventBuffer {
    buf: bytes::BytesMut,
    scanned: usize,
    line_end: bool,
}

pub(super) struct EventFrame {
    pub wire: Bytes,
    pub complete: bool,
}

impl EventFrame {
    pub fn text(&self) -> Result<Cow<'_, str>, std::str::Utf8Error> {
        Ok(normalize_lines(std::str::from_utf8(&self.wire)?))
    }

    pub(super) fn decode(&self) -> Result<Option<serde_json::Value>, &'static str> {
        let text = self.text().map_err(|_| "invalid UTF-8 in upstream event")?;
        decode_event(&text)
    }

    /// A lossy copy is for recovering terminal counters only. Never pass it
    /// to a tool parser or return it to a client.
    fn observation(&self) -> Cow<'_, str> {
        normalize_lines(&String::from_utf8_lossy(&self.wire))
            .into_owned()
            .into()
    }

    /// Show a complete event to an observer. A cut or damaged one is not shown.
    pub(super) fn show(&self, observer: &mut impl FnMut(&str)) {
        if let (true, Ok(event)) = (self.complete, self.text()) {
            observer(&event);
        }
    }

    pub(super) fn transform(&self, converter: &mut impl SseTransform, reset: bool) -> Vec<u8> {
        let Ok(text) = self.text() else {
            return converter.on_unconfirmed(&self.observation(), Unconfirmed::InvalidUtf8);
        };
        if self.complete {
            let event = text.strip_suffix("\n\n").unwrap_or(&text);
            if event.trim().is_empty() {
                return Vec::new();
            }
            converter.on_event(event)
        } else if reset {
            converter.on_unconfirmed(&text, Unconfirmed::Reset)
        } else {
            converter.on_unconfirmed(&text, Unconfirmed::Eof)
        }
    }
}

fn normalize_lines(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into()
    } else {
        text.into()
    }
}

impl EventBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// LF, CRLF and lone CR each end one line (HTML §9.2.6). Wait for the
    /// next chunk to decide a trailing CR. Only EOF releases an unframed tail.
    pub(super) fn frames(
        &mut self,
        chunk: &[u8],
        eof: bool,
    ) -> impl Iterator<Item = EventFrame> + '_ {
        self.buf.extend_from_slice(chunk);
        std::iter::from_fn(move || {
            while let Some(&byte) = self.buf.get(self.scanned) {
                let newline = match byte {
                    b'\r' => match self.buf.get(self.scanned + 1) {
                        None if !eof => return None,
                        Some(b'\n') => {
                            self.scanned += 1;
                            true
                        }
                        _ => true,
                    },
                    _ => byte == b'\n',
                };
                self.scanned += 1;
                let blank = self.line_end && newline;
                self.line_end = newline;
                if blank {
                    return Some(self.split(true));
                }
            }
            (eof && !self.buf.is_empty()).then(|| self.split(false))
        })
    }

    fn split(&mut self, complete: bool) -> EventFrame {
        self.line_end = false;
        let n = std::mem::take(&mut self.scanned);
        EventFrame {
            wire: self.buf.split_to(n).freeze(),
            complete,
        }
    }

    /// Return normalized, nonblank events without the final separator.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.frames(chunk, false)
            .filter_map(|frame| {
                let text = frame.text().ok()?;
                let event = text.strip_suffix("\n\n")?;
                (!event.trim().is_empty()).then(|| event.to_owned())
            })
            .collect()
    }

    /// At EOF observers can still recover usage from a final JSON record.
    #[cfg(test)]
    pub fn take_remainder(&mut self) -> Option<String> {
        let frame = self.frames(&[], true).next()?;
        let text = frame.text().ok()?;
        (!text.trim().is_empty()).then(|| text.into_owned())
    }
}

/// Responses includes both cache subsets in the prompt and reasoning in
/// output. Without a numeric prompt, the subsets are still measurements,
/// but neither a bound on them nor the fresh count is known.
pub(crate) fn responses_usage(usage: &serde_json::Value, provider: &str) -> StreamUsage {
    let input = usage["input_tokens"].as_u64();
    let details = &usage["input_tokens_details"];
    let subset = |field: &str, limit: Option<u64>| {
        let count = details[field].as_u64()?;
        if let Some(limit) = limit.filter(|&limit| count > limit) {
            tracing::warn!(
                provider,
                field,
                count,
                limit,
                "clamping malformed Responses usage"
            );
            return Some(limit);
        }
        Some(count)
    };
    let read = subset("cached_tokens", input);
    let remaining = input.map(|total| total - read.unwrap_or(0));
    let write = subset("cache_write_tokens", remaining);
    StreamUsage {
        input_tokens: remaining.map(|n| n - write.unwrap_or(0)),
        output_tokens: usage["output_tokens"].as_u64(),
        cache_read_input_tokens: read,
        cache_creation_input_tokens: write,
        cache_creation_extended: extended_cache_writes(usage, write),
        // The Codex gateway echoes "default" even on priority requests.
        ..Default::default()
    }
}

/// The last event field determines the event name, even for a keepalive.
pub(crate) fn event_name(event: &str) -> Option<&str> {
    event
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("event:").map(str::trim))
}

/// SSE joins data fields with LF; borrow the common single-line payload.
pub(crate) fn event_data(event: &str) -> Option<Cow<'_, str>> {
    let mut lines = event.lines().filter_map(|line| {
        let data = line.strip_prefix("data:")?;
        Some(data.strip_prefix(' ').unwrap_or(data))
    });
    let mut data = Cow::Borrowed(lines.next()?);
    for line in lines {
        data.to_mut().push('\n');
        data.to_mut().push_str(line);
    }
    Some(data)
}

pub(crate) fn event_json(event: &str) -> Option<serde_json::Value> {
    serde_json::from_str(event_data(event)?.trim()).ok()
}

/// Client adapters and native metering must agree on which records
/// are keepalives. A premature `[DONE]` is neither a keepalive nor a terminal.
pub(super) fn decode_event(text: &str) -> Result<Option<serde_json::Value>, &'static str> {
    let Some(data) = event_data(text) else {
        return Ok(None);
    };
    let data = data.trim();
    match serde_json::from_str(data) {
        Ok(value) => Ok(Some(value)),
        Err(_)
            if data.is_empty()
                || (data != "[DONE]" && matches!(event_name(text), Some("ping" | "heartbeat"))) =>
        {
            Ok(None)
        }
        Err(_) => Err("upstream stream ended without a valid response event"),
    }
}

pub(super) fn native_error(v: &serde_json::Value) -> bool {
    v["type"] == "error" || v["error"].is_object()
}

/// The first terminal owns the usage, even if its response cannot be delivered.
fn terminal_payload(event: &serde_json::Value) -> Option<&serde_json::Value> {
    match event["type"].as_str()? {
        "response.completed" | "response.incomplete" | "response.failed" => {
            Some(&event["response"])
        }
        _ => None,
    }
}

/// A sparse gateway completion can omit the output array (use item.done) or
/// return an explicit completed array without an ID. An empty object is neither.
pub(super) fn native_terminal(
    event: &serde_json::Value,
) -> Option<Result<&serde_json::Value, &'static str>> {
    let response = terminal_payload(event)?;
    let valid = if !response.is_object() {
        false
    } else if event["type"] == "response.completed" && !response_failed(response) {
        let identified = match response.get("id") {
            Some(id) => id.as_str().is_some_and(|s| !s.trim().is_empty()),
            None => response["status"] == "completed" && response["output"].is_array(),
        };
        identified
            && response
                .get("status")
                .is_none_or(|s| s == "completed" || s == "incomplete")
            && response.get("output").is_none_or(|v| v.is_array())
    } else {
        true
    };
    Some(valid.then_some(response).ok_or("invalid terminal response"))
}

/// Enough history to decide whether a missing final blank line can be
/// supplied. A sparse terminal can complete an earlier argument prefix, so
/// checking just the terminal's output array is not sufficient.
#[derive(Debug, Default)]
pub(crate) struct ResponseBoundary {
    id: Option<String>,
    sequence: Option<u64>,
    saw_event: bool,
    saw_tool: bool,
}

impl ResponseBoundary {
    pub(super) fn accepts(&mut self, event: &serde_json::Value, complete: bool) -> bool {
        let kind = event["type"].as_str().unwrap_or_default();
        if complete {
            self.observe(kind, event);
            return true;
        }
        if kind == "response.created" && !self.saw_event {
            let response = &event["response"];
            return response["id"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty())
                && response["status"] == "in_progress"
                && response["error"].is_null()
                && event["sequence_number"].is_u64()
                && plain_output(response);
        }
        // Bare terminal-only recordings retain their original bytes; the
        // JSON adapter still checks the envelope with native_terminal.
        if !self.saw_event && terminal_payload(event).is_some() {
            return plain_output(&event["response"]);
        }
        self.allows_eof(event)
    }

    pub(crate) fn observe(&mut self, kind: &str, event: &serde_json::Value) {
        self.saw_event = true;
        if kind == "response.created" && self.id.is_none() {
            self.id = event["response"]["id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned);
        }
        self.sequence = self.sequence.max(event["sequence_number"].as_u64());
        self.saw_tool |= match kind {
            "response.output_item.added" | "response.output_item.done" => {
                !plain_item(&event["item"])
            }
            _ => {
                kind.starts_with("response.function_call_arguments.")
                    || kind.starts_with("response.custom_tool_call_input.")
            }
        };
    }

    pub(crate) fn allows_eof(&self, event: &serde_json::Value) -> bool {
        let response = &event["response"];
        if self.saw_tool || !plain_output(response) {
            return false;
        }
        let terminal = native_terminal(event);
        let status = match event["type"].as_str() {
            Some("response.completed") if response["error"].is_null() => "completed",
            Some("response.incomplete") => "incomplete",
            Some("response.failed") => "failed",
            _ => return false,
        };
        terminal.is_some_and(|r| r.is_ok())
            && self.id.as_deref().is_some_and(|id| response["id"] == id)
            && response["status"] == status
            && event["sequence_number"]
                .as_u64()
                .is_some_and(|n| Some(n) > self.sequence)
    }
}

fn plain_output(response: &serde_json::Value) -> bool {
    response.get("output").is_none_or(|out| {
        out.as_array()
            .is_some_and(|items| items.iter().all(plain_item))
    })
}

fn plain_item(item: &serde_json::Value) -> bool {
    matches!(item["type"].as_str(), Some("message" | "reasoning"))
        && item.get("call_id").is_none()
        && item.get("arguments").is_none()
}

/// Usage from one complete Messages or Responses event, best-effort.
#[cfg(test)]
pub fn extract_usage(event: &str) -> Option<StreamUsage> {
    usage_in_event(&event_json(event)?)
}

fn usage_in_event(value: &serde_json::Value) -> Option<StreamUsage> {
    match value.get("type")?.as_str()? {
        "message_start" => {
            let usage = value.get("message")?.get("usage")?;
            let written = usage["cache_creation_input_tokens"].as_u64();
            // Output at start is provisional. Only cumulative message_delta usage
            // can close that side of the measurement.
            let start = StreamUsage {
                input_tokens: usage["input_tokens"].as_u64(),
                cache_read_input_tokens: usage["cache_read_input_tokens"].as_u64(),
                cache_creation_input_tokens: written,
                cache_creation_extended: extended_cache_writes(usage, written),
                web_search_requests: web_search_requests(usage),
                served_fast: served_speed(usage),
                us_inference: us_inference(usage),
                ..Default::default()
            };
            (start != StreamUsage::default()).then_some(start)
        }
        "message_delta" => Some(StreamUsage {
            output_tokens: Some(value.get("usage")?.get("output_tokens")?.as_u64()?),
            ..Default::default()
        }),
        _ => {
            let usage = responses_usage(terminal_payload(value)?.get("usage")?, "codex");
            (usage != StreamUsage::default()).then_some(usage)
        }
    }
}

/// Usage observer for one relayed Messages or Responses stream: folds every event, then
/// [`Self::finish`] yields the request's [`StreamUsage`].
///
/// Anthropic `message_delta` counters are cumulative when present (the SDK
/// bridge includes final input/cache totals after internal WebSearch rounds).
/// `usage.iterations` is cumulative too (the final `message_delta` carries
/// the updated array, advisor-tool "Streaming"), so the latest usage object
/// carrying one is kept; `fallback` content blocks and the `message_start`
/// model are kept to price a fallback-served turn.
#[derive(Debug, Default)]
pub struct UsageObserver {
    usage: StreamUsage,
    /// One native Responses request has one terminal, even on failure or
    /// when the final envelope is repeated. Messages deltas stay cumulative.
    responses_terminal: bool,
    /// The latest `usage` object that carried `iterations`.
    iterations: Option<serde_json::Value>,
    hops: Vec<FallbackHop>,
    start_model: Option<String>,
    /// The stream's `stop_reason` and refusal category (`message_delta`
    /// `delta.stop_reason` / `delta.stop_details.category`), and whether the
    /// CURRENT attempt relayed a non-empty content delta (reset at each
    /// `fallback` block) — for [`unbilled_refusal`].
    stop_reason: Option<String>,
    refusal_category: Option<String>,
    streamed_output: bool,
}

impl UsageObserver {
    /// The first Responses terminal closes both observations. Later events
    /// still travel to the client byte-for-byte, but cannot change the outcome.
    fn observe_relay(
        &mut self,
        frame: &EventFrame,
        timing: &mut StreamTiming,
        native: Option<&mut ResponseBoundary>,
    ) {
        if self.responses_terminal {
            return;
        }
        let text = frame.text().unwrap_or_else(|_| {
            timing.saw_error_event = true;
            frame.observation()
        });
        let Some(boundary) = native else {
            timing.on_payload(text.as_bytes());
            self.observe(&text);
            return;
        };
        match decode_event(&text) {
            Ok(Some(v)) => {
                // The terminal decides the outcome. The codex client reads on
                // past an error event whose code it does not know.
                if !native_error(&v) {
                    timing.on_payload(text.as_bytes());
                }
                if !boundary.accepts(&v, frame.complete) {
                    timing.saw_error_event = true;
                }
                if v["type"] == "response.created" || terminal_payload(&v).is_some() {
                    self.usage.observe_response_model("codex", &v["response"]);
                }
                self.observe_value(v, &text);
            }
            Ok(None) => {}
            Err(_) => timing.saw_error_event = true,
        }
    }

    /// Fold one complete SSE event. Malformed events are ignored.
    pub fn observe(&mut self, event: &str) {
        if !self.responses_terminal {
            if let Some(v) = event_json(event) {
                self.observe_value(v, event);
            }
        }
    }

    fn observe_value(&mut self, v: serde_json::Value, event: &str) {
        self.responses_terminal = terminal_payload(&v).is_some();
        match v["type"].as_str() {
            Some("message_delta") => {
                if let Some(reason) = v
                    .pointer("/delta/stop_reason")
                    .and_then(serde_json::Value::as_str)
                {
                    self.stop_reason = Some(reason.to_string());
                    self.refusal_category = v
                        .pointer("/delta/stop_details/category")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                }
                let u = &v["usage"];
                self.usage.input_tokens = u["input_tokens"].as_u64().or(self.usage.input_tokens);
                self.usage.output_tokens = u["output_tokens"].as_u64().or(self.usage.output_tokens);
                if let Some(n) = u["cache_read_input_tokens"].as_u64() {
                    self.usage.cache_read_input_tokens = Some(n);
                }
                if let Some(n) = u["cache_creation_input_tokens"].as_u64() {
                    self.usage.cache_creation_input_tokens = Some(n);
                }
                // The TTL split and the web-search count are cumulative like
                // the counters; the split is clamped to the total at finish.
                if let Some(n) = extended_split(u) {
                    self.usage.cache_creation_extended = Some(n);
                }
                if let Some(n) = web_search_requests(u) {
                    self.usage.web_search_requests = Some(n);
                }
                if let Some(fast) = served_speed(u) {
                    self.usage.served_fast = Some(fast);
                }
                if us_inference(u) {
                    self.usage.us_inference = true;
                }
                if u.get("iterations").is_some() {
                    self.iterations = Some(u.clone());
                }
                return;
            }
            Some("message_start") => {
                self.start_model = v
                    .pointer("/message/model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                if let Some(u) = v
                    .pointer("/message/usage")
                    .filter(|u| u.get("iterations").is_some())
                {
                    self.iterations = Some(u.clone());
                }
            }
            Some("content_block_start") => {
                if let Some(hop) = FallbackHop::from_block(&v["content_block"]) {
                    self.hops.push(hop);
                    // A fallback block starts the next attempt: the refusal
                    // rule applies to the attempt whose counters are priced
                    // (the last one), so only ITS output counts.
                    self.streamed_output = false;
                }
                return;
            }
            Some("content_block_delta") => {
                if !self.streamed_output && contains_content_delta(event.as_bytes()) {
                    self.streamed_output = true;
                }
                return;
            }
            _ => {}
        }
        if let Some(observed) = usage_in_event(&v) {
            self.usage.add(observed);
        }
    }

    /// The request's usage: the counters, the sub-usages the top level leaves
    /// out, and the served model of a fallback turn.
    ///
    /// On a fallback-served turn the four counters come from the
    /// `fallback_message` entry: "The top-level `usage` counts describe only
    /// the attempt that produced the returned message" (refusals-and-
    /// fallback, read 2026-11-11), while `message_start` may carry the
    /// DECLINING model's usage and a final `message_delta` need not repeat
    /// every counter. So does the extended-TTL write subset (#278).
    pub fn finish(self) -> StreamUsage {
        let mut usage = self.usage;
        // A later delta may report a total below an earlier split.
        usage.cache_creation_extended = usage
            .cache_creation_extended
            .zip(usage.cache_creation_input_tokens)
            .map(|(extended, total)| extended.min(total));
        let iterations = self.iterations.unwrap_or(serde_json::Value::Null);
        if let Some(served) = iterations
            .get("iterations")
            .and_then(serde_json::Value::as_array)
            .and_then(|its| {
                its.iter()
                    .rev()
                    .find(|it| iteration_kind(it) == "fallback_message")
            })
        {
            let count = |key: &str| served.get(key).and_then(serde_json::Value::as_u64);
            usage.input_tokens = count("input_tokens");
            usage.output_tokens = count("output_tokens");
            usage.cache_read_input_tokens = count("cache_read_input_tokens");
            usage.cache_creation_input_tokens = count("cache_creation_input_tokens");
            // Its TTL split too (#278): message_start's belongs to the
            // declining attempt. The web-search count is request-level
            // (`usage.server_tool_use`) and stays as observed.
            usage.cache_creation_extended =
                extended_cache_writes(served, usage.cache_creation_input_tokens);
        }
        (usage.sub_usage, usage.sub_speeds) =
            uncounted_iterations_with_speeds(&iterations, &self.hops)
                .unwrap_or_default()
                .into_iter()
                .unzip();
        usage.unbilled_refusal = unbilled_refusal(
            self.stop_reason.as_deref(),
            self.refusal_category.as_deref(),
            usage.output_tokens,
            self.streamed_output,
        );
        if let Some(model) =
            fallback_served_model(&iterations, &self.hops, self.start_model.as_deref())
        {
            usage.served_model = Some(model);
        }
        usage
    }
}

/// Wall-clock landmarks of one relayed stream, captured inside the pump and
/// handed to `finish` for activity timing (perf telemetry v1):
/// - `first_byte` — the instant the FIRST successful upstream body chunk
///   arrived (TTFB).
/// - `first_content` — the instant the FIRST `content_block_delta` event was
///   observed on the downstream-normalized output ("first streamed output
///   delta"; text_delta / thinking_delta / input_json_delta alike —
///   deliberately NOT text-only, so thinking time stays inside the
///   post-delta window and the numerator/denominator agree).
///
/// `None` means the stream ended before that landmark. Instants (not
/// durations) so `finish` can compute offsets against the request's own
/// start.
#[derive(Debug, Clone, Copy, Default)]
pub struct StreamTiming {
    pub first_byte: Option<std::time::Instant>,
    pub first_content: Option<std::time::Instant>,
    /// The instant the pump observed the upstream stream END (EOF or error)
    /// — captured INSIDE the pump, before any finish-side raw-io/trace/log
    /// work, so the post-delta span never absorbs post-processing time.
    pub stream_end: Option<std::time::Instant>,
    /// An SSE `error` event was observed on the stream — a protocol-level
    /// provider failure that arrives under a transport-clean HTTP 200.
    pub saw_error_event: bool,
    /// The CLIENT disconnected mid-relay. Not a provider failure — and the
    /// stream was truncated on OUR side, so no post-delta span may be
    /// claimed from it (see [`Self::gen_ms`]).
    pub client_gone: bool,
}

impl StreamTiming {
    /// Record a successful body-chunk arrival (first call wins).
    pub fn on_chunk(&mut self) {
        if self.first_byte.is_none() {
            self.first_byte = Some(std::time::Instant::now());
        }
    }

    /// Observe an SSE payload headed to the client; latches `first_content`
    /// on the first content delta and flags protocol-level `error` events.
    pub fn on_payload(&mut self, payload: &[u8]) {
        if self.first_content.is_none() && contains_content_delta(payload) {
            self.first_content = Some(std::time::Instant::now());
        }
        if !self.saw_error_event && contains_error_event(payload) {
            self.saw_error_event = true;
        }
    }

    /// Record that the upstream stream ended NOW (first call wins).
    pub fn on_stream_end(&mut self) {
        if self.stream_end.is_none() {
            self.stream_end = Some(std::time::Instant::now());
        }
    }

    /// The stream-side post-delta span in millis (first delta → stream end),
    /// when both landmarks were observed. `None` after a client disconnect —
    /// the relay stopped pulling, so the span would measure OUR truncation,
    /// not the provider's generation.
    pub fn gen_ms(&self) -> Option<u64> {
        if self.client_gone {
            return None;
        }
        let (fc, end) = (self.first_content?, self.stream_end?);
        Some(u64::try_from(end.saturating_duration_since(fc).as_millis()).unwrap_or(u64::MAX))
    }
}

/// Whether `payload` carries an SSE `error` event (event name line or JSON
/// `data.type == "error"`) — the protocol-level failure marker.
pub fn contains_error_event(payload: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(payload) else {
        return false;
    };
    // The relay normally supplies one normalized frame, but a transformed
    // payload may contain several CRLF (or lone CR) separated events.
    let text = normalize_lines(text);
    for chunk in text.split("\n\n") {
        let failed =
            |kind: &str| matches!(kind, "error" | "response.failed" | "response.incomplete");
        if chunk.lines().any(|line| {
            line.strip_prefix("event:")
                .is_some_and(|name| failed(name.trim()))
        }) {
            return true;
        }
        if let Some(value) = event_json(chunk) {
            // Gemini API errors are {"error":{code,message,status}}, without a type.
            if value["type"].as_str().is_some_and(failed)
                || native_terminal(&value).is_some_and(|terminal| {
                    // A nested cap returns usable partial output but must not
                    // replace a complete turn, just like response.incomplete.
                    terminal.map_or(true, |r| response_failed(r) || r["status"] == "incomplete")
                })
                || (value.get("type").is_none() && value["error"].is_object())
            {
                return true;
            }
        }
    }
    false
}

/// Whether `payload` carries a NON-EMPTY Anthropic `content_block_delta`
/// event — the "first streamed output delta" latch for [`StreamTiming`].
/// Structured check (not a substring scan): each complete SSE event is
/// identified by its `event:` name line or its JSON `data.type`, and only a
/// delta whose `text` / `thinking` / `partial_json` value is non-empty
/// counts — framing, empty deltas, and lifecycle events that merely CONTAIN
/// the token (e.g. a tool named after it) can never latch. Called only until
/// the first latch, so the per-event JSON parse is bounded.
pub fn contains_content_delta(payload: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(payload) else {
        return false;
    };
    for chunk in text.split("\n\n") {
        for line in chunk.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim()) {
                    if matches!(
                        v["type"].as_str(),
                        Some(
                            "response.output_text.delta"
                                | "response.function_call_arguments.delta"
                                | "response.custom_tool_call_input.delta"
                                | "response.reasoning_summary_text.delta"
                        )
                    ) && v["delta"].as_str().is_some_and(|s| !s.is_empty())
                    {
                        return true;
                    }
                    if genai_content(&v) {
                        return true;
                    }
                }
            }
        }
        let mut named_delta = false;
        let mut data: Option<&str> = None;
        for line in chunk.lines() {
            if let Some(name) = line.strip_prefix("event:") {
                named_delta = name.trim() == "content_block_delta";
            } else if let Some(d) = line
                .strip_prefix("data: ")
                .or_else(|| line.strip_prefix("data:"))
            {
                data = Some(d.trim());
            }
        }
        let Some(data) = data else { continue };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        let typed_delta =
            value.get("type").and_then(serde_json::Value::as_str) == Some("content_block_delta");
        if !(named_delta || typed_delta) {
            continue;
        }
        let non_empty = value.get("delta").is_some_and(|d| {
            ["text", "thinking", "partial_json"].iter().any(|k| {
                d.get(k)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|v| !v.is_empty())
            })
        });
        if non_empty {
            return true;
        }
    }
    false
}

/// Whether a Gemini API frame (the genai ingress's native relay) carries
/// output: a part with non-empty text or a function call.
fn genai_content(frame: &serde_json::Value) -> bool {
    frame.get("type").is_none()
        && frame
            .pointer("/candidates/0/content/parts")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("functionCall").is_some()
                        || part
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|text| !text.is_empty())
                })
            })
}

/// Why a buffered record cannot be treated as a complete SSE event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unconfirmed {
    Eof,
    Reset,
    InvalidUtf8,
}

/// Stateful per-request SSE transformer: upstream events in, downstream SSE
/// bytes out. The codex provider's Responses→Anthropic converter implements
/// this; the Anthropic passthrough never goes through it (byte-identity path
/// untouched).
pub trait SseTransform: Send {
    /// One COMPLETE upstream event (terminated `\n\n` already stripped) →
    /// zero or more downstream SSE bytes.
    fn on_event(&mut self, event: &str) -> Vec<u8>;

    /// Only a clean tail is eligible for protocol-specific recovery. On a
    /// reset or invalid UTF-8 the text is for usage observation only.
    fn on_unconfirmed(&mut self, _event: &str, _reason: Unconfirmed) -> Vec<u8> {
        Vec::new()
    }

    /// The answer has had its last event: nothing after it matters to the client
    /// or to the bill, so neither waits for the connection to end.
    fn done(&self) -> bool {
        false
    }

    /// Upstream ended (cleanly or not) — flush any termination events. An answer
    /// that is not whole must end with an error event here, unless it had one: the
    /// relay takes an answer without one for whole.
    fn on_end(&mut self) -> Vec<u8>;

    /// Provider measurements, independent of client delivery.
    fn usage(&self) -> StreamUsage;
}

/// Relay an upstream SSE response through a [`SseTransform`]: upstream
/// chunks are reassembled into complete events, each event is fed to the
/// transform, and the transform's OUTPUT bytes are what the client receives
/// (this is the codex path; the byte-identity path is
/// [`passthrough_body`]). Backpressure/disconnect semantics are identical to
/// the passthrough pump.
///
/// `finish` receives the transform's usage, THREE independent observe-only
/// buffers, the upstream error if one cut the answer short, the finished
/// transform, and the timing, which knows whether the client disconnected:
/// - `captured` — the first `capture_limit` emitted bytes (short debug log
///   excerpt).
/// - `raw_captured` — the first `raw_capture_limit` emitted bytes (raw-io
///   full-payload tee).
/// - `upstream_captured` — the first `raw_capture_limit` UPSTREAM bytes,
///   verbatim as they arrived BEFORE transformation (the raw viewer's
///   api→proxy payload; 4-payload UI-8). They end with the answer: a `[DONE]`
///   that comes after it is not waited for.
///
/// The first two are filled from the same emitted output, capped
/// independently; the third observes the inbound chunks. Each emitted chunk is
/// `tx.send`'d to the client FIRST; the copies are a side effect. Callers move
/// the account lease into `finish` (never switch mid-stream).
///
/// `on_event` sees every complete upstream event before the client is sent
/// what the transform made of it.
pub fn transform_body<T, E, F>(
    upstream: reqwest::Response,
    mut transform: T,
    capture_limit: usize,
    raw_capture_limit: usize,
    mut on_event: E,
    finish: F,
) -> axum::body::Body
where
    T: SseTransform + 'static,
    E: FnMut(&str) + Send + 'static,
    // `finish` also receives the finished transform (for converter-level detail
    // like the codex trace's raw usage / event count).
    F: FnOnce(StreamUsage, Vec<u8>, RawCapture, RawCapture, Option<String>, &T, StreamTiming)
        + Send
        + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut events = EventBuffer::new();
        let mut captured: Vec<u8> = Vec::new();
        let mut raw_captured = RawCapture::new(raw_capture_limit);
        let mut upstream_captured = RawCapture::new(raw_capture_limit);
        let mut error: Option<String> = None;
        let mut timing = StreamTiming::default();
        let mut stream = Box::pin(upstream.bytes_stream());
        'pump: loop {
            // A model can think for minutes without a word for the client. When that
            // one has left, no failed send would tell.
            let next = tokio::select! {
                _ = tx.closed() => {
                    timing.client_gone = true;
                    break;
                }
                next = stream.next() => next,
            };
            let (chunk, eof) = match next {
                Some(Ok(chunk)) => {
                    timing.on_chunk();
                    upstream_captured.push(&chunk);
                    (chunk, false)
                }
                Some(Err(err)) => {
                    error = Some(error_chain(&err));
                    (Bytes::new(), true)
                }
                None => (Bytes::new(), true),
            };
            if eof {
                timing.on_stream_end();
            }
            for frame in events.frames(&chunk, eof) {
                frame.show(&mut on_event);
                let out = frame.transform(&mut transform, error.is_some());
                if out.is_empty() {
                    continue;
                }
                timing.on_payload(&out);
                let bytes = Bytes::from(out);
                if tx.send(Ok(bytes.clone())).await.is_err() {
                    timing.client_gone = true;
                    break 'pump;
                }
                capture(&mut captured, &bytes, capture_limit);
                raw_captured.push(&bytes);
            }
            if eof || transform.done() {
                break;
            }
        }
        timing.on_stream_end();
        // An answer without its last event is dropped, and that cancels what a client
        // that left no longer wants. First of all: `finish` writes files.
        if transform.done() {
            drain(stream);
        } else {
            drop(stream);
        }
        let tail = Bytes::from(transform.on_end());
        if !tail.is_empty() && !timing.client_gone {
            if tx.send(Ok(tail.clone())).await.is_ok() {
                timing.on_payload(&tail);
                capture(&mut captured, &tail, capture_limit);
                raw_captured.push(&tail);
            } else {
                timing.client_gone = true;
            }
        }
        // An answer is whole with its last event, whatever the connection does
        // after that. Before it, the transform has just ended with an error
        // event: a broken body on top could overtake that event in hyper.
        let error = error.filter(|_| timing.saw_error_event);
        finish(
            transform.usage(),
            captured,
            raw_captured,
            upstream_captured,
            error,
            &transform,
            timing,
        );
    });
    axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))
}

/// How long [`drain`] waits for the end of a connection. Of 696 recorded answers of
/// the Codex backend none took more than 0.2 s (2026-12-28). When a provider keeps
/// its connections open, no more of them are held here than there were answers in
/// the last second.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(1);

/// Read what comes after an answer. A connection that was not read to its end is
/// closed, and the next request would have to open a new one. The time limit holds
/// also when there is always more to read at once: the reads are cooperative.
pub(super) fn drain<T, E>(
    mut rest: impl tokio_stream::Stream<Item = Result<T, E>> + Unpin + Send + 'static,
) {
    tokio::spawn(tokio::time::timeout(DRAIN, async move {
        while let Some(Ok(_)) = tokio::task::coop::cooperative(rest.next()).await {}
    }));
}

fn capture(captured: &mut Vec<u8>, chunk: &[u8], limit: usize) {
    if captured.len() < limit {
        let room = limit - captured.len();
        captured.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
}

/// Observe-only accumulator for the raw-io full-payload tee: keeps at most
/// `limit` bytes (memory bound) while counting the TOTAL bytes seen, so a body
/// that overflows the cap can still be truncation-marked with the exact dropped
/// count — unlike a bare `Vec` cap, which loses the overflow size. Filled AFTER
/// each chunk is forwarded to the client; it never feeds back into the stream.
#[derive(Debug, Default)]
pub struct RawCapture {
    bytes: Vec<u8>,
    total: usize,
    limit: usize,
}

impl RawCapture {
    /// A tee bounded to `limit` retained bytes.
    pub fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            total: 0,
            limit,
        }
    }

    /// Observe a chunk already forwarded to the client: count all of it, retain
    /// up to the cap.
    pub fn push(&mut self, chunk: &[u8]) {
        self.total = self.total.saturating_add(chunk.len());
        capture(&mut self.bytes, chunk, self.limit);
    }

    /// Total bytes seen (including those dropped past the cap).
    pub fn total(&self) -> usize {
        self.total
    }

    /// The retained (bounded) bytes; the kept prefix when the body overflowed.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Relay an upstream SSE response as an axum body, observing usage on the
/// side. The pump task ends when upstream finishes OR the client disconnects
/// (the channel receiver is dropped, `send` fails, and we stop polling
/// upstream — dropping the `reqwest::Response` closes the upstream stream).
///
/// `finish` runs exactly once when the relay ends, with the accumulated usage,
/// TWO independent observe-only buffers, and the upstream error if one aborted
/// the stream:
/// - `captured` — the first `capture_limit` relayed bytes (the short debug
///   request-log excerpt, typically 8 KiB).
/// - `raw_captured` — the first `raw_capture_limit` relayed bytes (the raw-io
///   full-payload tee, typically `max_body_bytes` = 8 MiB).
///
/// Both are filled from the SAME forwarded chunks but capped independently, so
/// the debug log stays a short excerpt while raw-io retains the full (bounded)
/// body. Each chunk is `tx.send`'d to the client FIRST; the copies are a side
/// effect that never blocks, slows, or mutates the relayed bytes.
///
/// Callers move the account lease into this closure so the account stays pinned
/// for the stream's lifetime — errors after this point propagate to the client
/// as a broken body, never as an account switch (never switch mid-stream).
///
/// `idle_timeout` bounds upstream silence: if the next chunk does not arrive
/// within it, the relay aborts the stream the same way a transport error does
/// (records an error string, forwards an `Err(io::Error)` on the body channel,
/// then breaks) so the client sees a broken body rather than hanging forever.
/// `finish` still runs exactly once on that path, dropping the moved-in lease —
/// so the account is released, not pinned. This is an inactivity ceiling, reset
/// on every received chunk; long legitimate LLM streams with quiet gaps below
/// the ceiling pass through untouched. Defense in depth with the same limit in
/// [`crate::proxy::uplink`].
///
/// `on_event` sees every complete upstream event before the chunk that
/// completes it is sent to the client.
pub fn passthrough_body<E, F>(
    upstream: reqwest::Response,
    capture_limit: usize,
    raw_capture_limit: usize,
    idle_timeout: Duration,
    mut on_event: E,
    finish: F,
) -> axum::body::Body
where
    E: FnMut(&str) + Send + 'static,
    F: FnOnce(StreamUsage, Vec<u8>, RawCapture, Option<String>, StreamTiming) + Send + 'static,
{
    let native_responses = upstream.extensions().get::<crate::routing::BackendGroup>()
        == Some(&crate::routing::BackendGroup::Codex);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut events = EventBuffer::new();
        let mut usage = UsageObserver::default();
        let mut boundary = native_responses.then(ResponseBoundary::default);
        let mut captured: Vec<u8> = Vec::new();
        let mut raw_captured = RawCapture::new(raw_capture_limit);
        let mut error: Option<String> = None;
        let mut timing = StreamTiming::default();
        let mut stream = Box::pin(upstream.bytes_stream());
        loop {
            let next = tokio::select! {
                _ = tx.closed() => { timing.client_gone=true; break; },
                item = tokio::time::timeout(idle_timeout, stream.next()) => item,
            };
            let item = match next {
                Ok(Some(item)) => item,
                // Upstream finished (stream exhausted).
                Ok(None) => break,
                // No byte for `idle_timeout`: abort like a transport error so
                // the client stops waiting and `finish` releases the lease.
                Err(_elapsed) => {
                    let detail = format!(
                        "upstream idle timeout: no bytes for {}s",
                        idle_timeout.as_secs_f64()
                    );
                    error = Some(detail.clone());
                    let _ = tx.send(Err(std::io::Error::other(detail))).await;
                    break;
                }
            };
            match item {
                Ok(chunk) => {
                    timing.on_chunk();
                    for frame in events.frames(&chunk, false) {
                        usage.observe_relay(&frame, &mut timing, boundary.as_mut());
                        frame.show(&mut on_event);
                    }
                    // Backpressure: bounded channel; client disconnect drops
                    // the receiver and we stop polling upstream. Send FIRST,
                    // then observe — the copies never delay the client.
                    if tx.send(Ok(chunk.clone())).await.is_err() {
                        timing.client_gone = true;
                        break;
                    }
                    capture(&mut captured, &chunk, capture_limit);
                    raw_captured.push(&chunk);
                }
                Err(err) => {
                    error = Some(error_chain(&err));
                    let _ = tx.send(Err(std::io::Error::other(err))).await;
                    break;
                }
            }
        }
        // Cancels what a client that left no longer wants, before anything is written.
        drop(stream);
        timing.on_stream_end();
        for frame in events.frames(&[], true) {
            usage.observe_relay(&frame, &mut timing, boundary.as_mut());
        }
        if native_responses && !usage.responses_terminal && !timing.client_gone {
            timing.saw_error_event = true;
            if error.is_none() {
                error = Some("Responses stream ended without a terminal event".into());
            }
        }
        finish(usage.finish(), captured, raw_captured, error, timing);
    });
    axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Not every relayed stream comes through [`crate::proxy::uplink`] with its own
    /// limit: the Agent SDK's does not.
    #[tokio::test]
    async fn a_stream_that_goes_silent_is_given_up() {
        let silent = tokio_stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b": hi\n\n"))])
            .chain(tokio_stream::pending());
        let response = http::Response::new(reqwest::Body::wrap_stream(silent));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let body = passthrough_body(
            response.into(),
            64,
            64,
            Duration::from_millis(50),
            |_: &str| {},
            move |_, bytes, _, error, _| {
                let _ = tx.send((bytes, error));
            },
        );
        let client = axum::body::to_bytes(body, 64);
        let client = tokio::time::timeout(Duration::from_secs(5), client).await;
        assert!(client.expect("not waited for").is_err(), "not an end");
        let (bytes, error) = rx.await.expect("the relay ends");
        assert_eq!(bytes, b": hi\n\n");
        assert_eq!(
            error.as_deref(),
            Some("upstream idle timeout: no bytes for 0.05s")
        );
    }

    /// An answer over a connection that the test holds open.
    fn over_open_connection(
        events: &'static [u8],
    ) -> (
        tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
        reqwest::Response,
    ) {
        let (connection, rest) = tokio::sync::mpsc::channel(1);
        let stream = tokio_stream::iter([Ok(Bytes::from_static(events))])
            .chain(tokio_stream::wrappers::ReceiverStream::new(rest));
        let answer = http::Response::new(reqwest::Body::wrap_stream(stream));
        (connection, answer.into())
    }

    const DONE: &[u8] = b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[]}}\n\n";
    const DELTA: &[u8] = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n";

    /// The client has its answer, and goes on, while the connection is still open.
    /// The rest is read all the same, so that the connection is used again, but not
    /// for long.
    #[tokio::test(start_paused = true)]
    async fn what_follows_an_answer_is_read_without_the_client() {
        let (start, soon) = (tokio::time::Instant::now(), Duration::from_secs(5));
        let (connection, answer) = over_open_connection(DONE);
        let converter = crate::provider::responses::ResponsesSseConverter::new();
        let finish = |_, _, _, _, _, _: &_, _| {};
        let body = transform_body(answer, converter, 64, 0, |_: &str| {}, finish);
        let client = axum::body::to_bytes(body, 8192);
        let body = tokio::time::timeout(soon, client)
            .await
            .expect("the last event ends it")
            .expect("body");
        assert!(body.ends_with(b"data: {\"type\":\"message_stop\"}\n\n"));
        for _ in 0..3 {
            let late = Ok(Bytes::from_static(b"data: [DONE]\n\n"));
            connection.send(late).await.expect("somebody reads");
        }
        let given_up = tokio::time::timeout(soon, connection.closed());
        given_up
            .await
            .expect("a connection that stays open is let go");
        assert_eq!(start.elapsed().as_secs(), 1);
    }

    /// Also when there is always more to read at once. Others run in the meantime.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_never_pauses_is_let_go() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        use std::task::{Context, Poll};
        const ALL: usize = 100_000;
        struct NeverPauses(std::sync::Arc<AtomicUsize>);
        impl tokio_stream::Stream for NeverPauses {
            type Item = Result<(), ()>;
            fn poll_next(
                self: std::pin::Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                Poll::Ready((self.0.fetch_add(1, Relaxed) < ALL).then_some(Ok(())))
            }
        }
        let read = std::sync::Arc::new(AtomicUsize::new(0));
        drain(NeverPauses(read.clone()));
        while read.load(Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        assert!(std::sync::Arc::strong_count(&read) > 1, "not at once");
        tokio::time::advance(DRAIN).await;
        while std::sync::Arc::strong_count(&read) > 1 {
            tokio::task::yield_now().await;
        }
        assert!(read.load(Relaxed) < ALL);
    }

    /// The client left in the middle of an answer, while the model says nothing.
    /// Reading on would let the provider finish what nobody wants, at the account's
    /// cost. The connection is dropped before anything is written down.
    #[tokio::test]
    async fn an_answer_that_nobody_waits_for_is_cancelled() {
        for converted in [true, false] {
            let (connection, answer) = over_open_connection(DELTA);
            let (tell, told) = tokio::sync::oneshot::channel();
            let end = move || tell.send(connection.is_closed()).expect("the test waits");
            let event = |_: &str| {};
            let body = if converted {
                let converter = crate::provider::responses::ResponsesSseConverter::new();
                let finish = move |_, _, _, _, _, _: &_, _| end();
                transform_body(answer, converter, 64, 0, event, finish)
            } else {
                let finish = move |_, _, _, _, _| end();
                passthrough_body(answer, 64, 0, Duration::from_secs(60), event, finish)
            };
            let mut body = body.into_data_stream();
            body.next().await.expect("an event").expect("bytes");
            drop(body);
            let dropped = tokio::time::timeout(DRAIN / 2, told).await;
            assert_eq!(dropped.expect("at once"), Ok(true), "{converted}");
        }
    }

    const MESSAGE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}";
    const MESSAGE_DELTA: &str =
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}";

    /// The genai ingress's native relay emits Gemini API frames: content
    /// latches TTFT, an error frame marks the stream failed, and neither
    /// shape is mistaken for the other.
    #[test]
    fn genai_frames_latch_content_and_errors() {
        let text = b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]}}]}\r\n\r\n";
        assert!(contains_content_delta(text));
        assert!(!contains_error_event(text));
        let call = b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"f\"}}]}}]}\r\n\r\n";
        assert!(contains_content_delta(call));
        let empty = b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]},\"finishReason\":\"STOP\"}]}\r\n\r\n";
        assert!(!contains_content_delta(empty));
        let error =
            b"data: {\"error\":{\"code\":500,\"message\":\"x\",\"status\":\"INTERNAL\"}}\r\n\r\n";
        assert!(contains_error_event(error));
        assert!(!contains_content_delta(error));
    }

    #[test]
    fn whole_event_in_one_chunk() {
        let mut buf = EventBuffer::new();
        let events = buf.push(format!("{MESSAGE_START}\n\n").as_bytes());
        assert_eq!(events, vec![MESSAGE_START.to_string()]);
    }

    /// A long answer read back in one piece gives the same events as the
    /// stream did, and does not take quadratic time (it took seconds).
    #[test]
    fn a_long_answer_in_one_chunk_equals_its_stream() {
        let event = |i: usize| format!("event: content_block_delta\ndata: {{\"i\":{i}}}");
        let whole: String = (0..50_000).map(|i| event(i) + "\n\n").collect();
        let mut buf = EventBuffer::new();
        let at_once = buf.push(format!("{whole}event: cut").as_bytes());
        assert_eq!(at_once.len(), 50_000);
        assert_eq!(at_once[49_999], event(49_999));
        assert_eq!(buf.take_remainder().as_deref(), Some("event: cut"));

        let mut buf = EventBuffer::new();
        let streamed: Vec<String> = whole
            .as_bytes()
            .chunks(97)
            .flat_map(|c| buf.push(c))
            .collect();
        assert!(streamed == at_once);
    }

    #[test]
    fn event_split_mid_line_across_chunks() {
        let whole = format!("{MESSAGE_START}\n\n");
        // Split in the middle of the JSON payload (mid-line).
        let (a, b) = whole.split_at(whole.len() / 2);
        let mut buf = EventBuffer::new();
        assert!(
            buf.push(a.as_bytes()).is_empty(),
            "incomplete event stays buffered"
        );
        assert_eq!(buf.push(b.as_bytes()), vec![MESSAGE_START.to_string()]);
    }

    #[test]
    fn event_split_mid_terminator() {
        // The "\n\n" terminator itself fragments across chunks.
        let mut buf = EventBuffer::new();
        assert!(buf.push(format!("{MESSAGE_DELTA}\n").as_bytes()).is_empty());
        assert_eq!(buf.push(b"\n"), vec![MESSAGE_DELTA.to_string()]);
    }

    #[test]
    fn multiple_events_in_one_chunk_plus_partial_tail() {
        let chunk = format!("{MESSAGE_START}\n\n{MESSAGE_DELTA}\n\nevent: partial\ndata: {{");
        let mut buf = EventBuffer::new();
        let events = buf.push(chunk.as_bytes());
        assert_eq!(
            events,
            vec![MESSAGE_START.to_string(), MESSAGE_DELTA.to_string()]
        );
        assert_eq!(
            buf.take_remainder(),
            Some("event: partial\ndata: {".to_string())
        );
    }

    #[test]
    fn one_byte_at_a_time_still_yields_the_event() {
        let whole = format!("{MESSAGE_DELTA}\n\n");
        let mut buf = EventBuffer::new();
        let mut events = Vec::new();
        for byte in whole.as_bytes() {
            events.extend(buf.push(&[*byte]));
        }
        assert_eq!(events, vec![MESSAGE_DELTA.to_string()]);
    }

    #[test]
    fn blank_only_events_are_skipped() {
        let mut buf = EventBuffer::new();
        assert!(buf.push(b"\n\n\n\n").is_empty());
        assert_eq!(buf.take_remainder(), None);
    }

    /// `MESSAGE_START` / `MESSAGE_DELTA` with CRLF line endings, the framing
    /// WHATWG HTML §9.2.6 allows next to LF and lone CR.
    fn crlf(event: &str) -> String {
        event.replace('\n', "\r\n")
    }

    #[test]
    fn crlf_events_are_split_and_handed_over_with_lf_lines() {
        let chunk = format!(
            "{}\r\n\r\n{}\r\n\r\n",
            crlf(MESSAGE_START),
            crlf(MESSAGE_DELTA)
        );
        let mut buf = EventBuffer::new();
        let events = buf.push(chunk.as_bytes());
        assert_eq!(
            events,
            vec![MESSAGE_START.to_string(), MESSAGE_DELTA.to_string()],
            "same events, `\\r` stripped, as the LF stream yields"
        );
        assert_eq!(buf.take_remainder(), None);
        // The parsers see exactly what they see on an LF stream.
        assert_eq!(extract_usage(&events[1]), extract_usage(MESSAGE_DELTA));
    }

    #[test]
    fn crlf_terminator_split_across_pushes_at_every_byte() {
        let whole = format!("{}\r\n\r\n", crlf(MESSAGE_DELTA));
        let bytes = whole.as_bytes();
        // Every split point, including between the `\r` and `\n` of each
        // half of the terminator.
        for cut in 1..bytes.len() {
            let mut buf = EventBuffer::new();
            let mut events = buf.push(&bytes[..cut]);
            events.extend(buf.push(&bytes[cut..]));
            assert_eq!(events, vec![MESSAGE_DELTA.to_string()], "cut at {cut}");
            assert_eq!(buf.take_remainder(), None, "cut at {cut}");
        }
        // And one byte at a time.
        let mut buf = EventBuffer::new();
        let mut events = Vec::new();
        for byte in bytes {
            events.extend(buf.push(&[*byte]));
        }
        assert_eq!(events, vec![MESSAGE_DELTA.to_string()]);
    }

    #[test]
    fn mixed_line_endings_terminate_events() {
        // `\r\n\n`, `\n\r\n` and lone-CR `\r\r` are all a line end
        // followed by a blank line.
        // The next event's first byte follows, so a trailing `\r` is decided.
        for terminator in ["\r\n\n", "\n\r\n", "\r\r", "\r\n\r\n", "\n\n"] {
            let chunk =
                format!("{MESSAGE_DELTA}{terminator}{MESSAGE_START}{terminator}event: tail");
            let mut buf = EventBuffer::new();
            assert_eq!(
                buf.push(chunk.as_bytes()),
                vec![MESSAGE_DELTA.to_string(), MESSAGE_START.to_string()],
                "{terminator:?}"
            );
            assert_eq!(
                buf.take_remainder(),
                Some("event: tail".to_string()),
                "{terminator:?}"
            );
        }
        // A trailing lone `\r` is held until the next byte decides it.
        let mut buf = EventBuffer::new();
        assert!(buf
            .push(format!("{MESSAGE_DELTA}\r\n\r").as_bytes())
            .is_empty());
        assert_eq!(buf.push(b"\n"), vec![MESSAGE_DELTA.to_string()]);
        // An unterminated CRLF tail comes back LF-normalized.
        let mut buf = EventBuffer::new();
        assert!(buf
            .push(crlf("event: partial\ndata: {").as_bytes())
            .is_empty());
        assert_eq!(
            buf.take_remainder(),
            Some("event: partial\ndata: {".to_string())
        );
    }

    #[test]
    fn extract_usage_message_start() {
        assert_eq!(
            extract_usage(MESSAGE_START),
            Some(StreamUsage {
                input_tokens: Some(25),
                output_tokens: None,
                // No cache keys in the payload → unavailable, not zero.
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
            })
        );
    }

    #[test]
    fn extract_usage_message_start_captures_cache_fields() {
        let event = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":2679,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":40000,\"output_tokens\":3}}}";
        assert_eq!(
            extract_usage(event),
            Some(StreamUsage {
                input_tokens: Some(2679),
                output_tokens: None,
                // Present in the payload → captured (explicit 0 stays Some(0)).
                cache_read_input_tokens: Some(40000),
                cache_creation_input_tokens: Some(0),
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: None,
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            })
        );
    }

    #[test]
    fn extract_usage_message_delta() {
        assert_eq!(
            extract_usage(MESSAGE_DELTA),
            Some(StreamUsage {
                input_tokens: None,
                output_tokens: Some(42),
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
            })
        );
    }

    #[test]
    fn extract_usage_ignores_other_events_and_malformed_json() {
        assert_eq!(
            extract_usage("event: content_block_delta\ndata: {\"type\":\"content_block_delta\"}"),
            None
        );
        assert_eq!(extract_usage("data: {not json"), None);
        assert_eq!(extract_usage("event: ping"), None);
        assert_eq!(
            extract_usage("data: {\"type\":\"message_start\",\"message\":{}}"),
            None,
            "missing usage payload is tolerated"
        );
    }

    #[test]
    fn wire_accounting_conserves_prompt_on_both_responses_paths() {
        use crate::provider::responses::ResponsesSseConverter;
        use serde_json::json;
        let split = json!({"cached_tokens":4000,"cache_write_tokens":7000,
            "cache_write_tokens_details":{"ttl_12h_tokens":9000}});
        for (prompt, details, fresh, read, write, extended) in [
            (Some(100), json!({}), Some(100), None, None, None),
            (
                Some(100),
                json!({"cached_tokens":0,"cache_write_tokens":0}),
                Some(100),
                Some(0),
                Some(0),
                None,
            ),
            (
                Some(100),
                json!({"cached_tokens":60,"cache_write_tokens":90,"cache_write_tokens_details":{"ttl_12h_tokens":80}}),
                Some(0),
                Some(60),
                Some(40),
                Some(40),
            ),
            (
                Some(100),
                json!({"cached_tokens":u64::MAX,"cache_write_tokens":1}),
                Some(0),
                Some(100),
                Some(0),
                None,
            ),
            // Zero bounds both cache counts. Null only leaves fresh input
            // unknown; the TTL split is still bounded by the write count.
            (Some(0), split.clone(), Some(0), Some(0), Some(0), Some(0)),
            (None, split, None, Some(4000), Some(7000), Some(7000)),
        ] {
            let raw = json!({"input_tokens":prompt,"input_tokens_details":details,
                "output_tokens":302,"output_tokens_details":{"reasoning_tokens":286}});
            let event = format!(
                "data: {}",
                json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[],"usage":raw}})
            );
            let expected = StreamUsage {
                input_tokens: fresh,
                output_tokens: Some(302),
                cache_read_input_tokens: read,
                cache_creation_input_tokens: write,
                cache_creation_extended: extended,
                ..Default::default()
            };
            let mut converter = ResponsesSseConverter::new();
            converter.on_event(&event);
            assert_eq!(converter.raw_usage(), Some(&raw));
            assert_eq!(converter.usage(), expected, "translated: {raw}");
            assert_eq!(extract_usage(&event), Some(expected), "native: {raw}");
        }
    }

    #[test]
    fn cloud_code_tail_cannot_publish_an_unframed_function_call() {
        use crate::provider::gemini::GeminiSseConverter;
        use crate::proxy::genai::response::NativeStream;
        let tail = r#"data: {"response":{"candidates":[{"finishReason":"STOP","content":{"parts":[{"functionCall":{"name":"inspect","args":{}}}]}}],"usageMetadata":{"promptTokenCount":13,"candidatesTokenCount":7}}}"#;
        let text = tail.replace(
            r#""functionCall":{"name":"inspect","args":{}}"#,
            r#""text":"hello""#,
        );
        for (wire, valid) in [(tail, false), (text.as_str(), true)] {
            let frame = EventFrame {
                wire: Bytes::copy_from_slice(wire.as_bytes()),
                complete: false,
            };
            let mut messages = GeminiSseConverter::with_model("m".into());
            let mut native = NativeStream::default();
            let a = frame.transform(&mut messages, false);
            let b = frame.transform(&mut native, false);
            for (mut output, end, usage) in [
                (a, messages.on_end(), messages.usage()),
                (b, native.on_end(), native.usage()),
            ] {
                output.extend(end);
                let body = String::from_utf8(output).unwrap();
                assert!(!body.contains("inspect"));
                assert_eq!(body.contains("hello"), valid);
                assert_eq!(body.contains("\"error\""), !valid);
                assert_eq!(usage.output_tokens, Some(7));
            }
        }
    }

    #[tokio::test]
    async fn translated_tool_bytes_need_confirmation_even_on_a_reset() {
        use crate::provider::responses::ResponsesSseConverter;
        let start = b"data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"r\"}}\n\n";
        let end = br#"data: {"type":"response.completed","sequence_number":1,"response":{"id":"r","status":"completed","output":[{"type":"function_call","call_id":"cut","name":"read","status":"completed","arguments":"{\"note\":\"X\"}"}],"usage":{"input_tokens":23,"output_tokens":7}}}"#;
        for (reset, invalid, separator, valid) in [
            (true, false, "", false),
            (false, true, "\n\n", false),
            (false, false, "\r", false),
            (false, false, "\r\r", true),
            // The answer was whole before the connection broke.
            (true, false, "\n\n", true),
        ] {
            let mut wire = [start.as_slice(), end.as_slice(), separator.as_bytes()].concat();
            if invalid {
                let pos = wire.iter().position(|b| *b == b'X').unwrap();
                wire[pos] = 0xff;
            }
            let mut chunks = wire
                .chunks(7)
                .map(|bytes| Ok(Bytes::copy_from_slice(bytes)))
                .collect::<Vec<_>>();
            if reset {
                chunks.push(Err(std::io::Error::other("reset")));
            }
            let response =
                http::Response::new(reqwest::Body::wrap_stream(tokio_stream::iter(chunks)));
            let (tx, rx) = tokio::sync::oneshot::channel();
            let converter = ResponsesSseConverter::new().with_client_delivery(true, None);
            let body = transform_body(
                response.into(),
                converter,
                8192,
                0,
                |_: &str| {},
                move |usage, bytes, _, _, error, converter, _| {
                    let _ = tx.send((usage, bytes, error, converter.error_message().is_some()));
                },
            );
            let delivered = axum::body::to_bytes(body, 8192)
                .await
                .expect("do not hide the SSE failure behind a broken HTTP body");
            let (usage, bytes, error, failed) = rx.await.unwrap();
            assert_eq!(delivered.as_ref(), bytes);
            assert_eq!(error.is_some(), reset && !valid, "{error:?}");
            let text = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(text.contains("\"cut\""), valid, "{text}");
            assert_eq!(text.matches("event: error").count(), usize::from(!valid));
            assert_eq!(failed, !valid);
            assert_eq!(
                (usage.input_tokens, usage.output_tokens),
                (Some(23), Some(7))
            );
        }
    }

    #[test]
    fn native_partial_completions_still_validate_id_output_and_status() {
        use serde_json::json;
        for response in [
            json!({"status":"incomplete", "output":[]}),
            json!({"id":" ", "status":"incomplete", "output":[]}),
            json!({"id":"partial", "status":"incomplete", "output":{}}),
            json!({"id":"partial", "status":"in_progress", "output":[]}),
            json!({"id":"partial", "status":null, "output":[]}),
        ] {
            let event = json!({"type":"response.completed", "response":response});
            assert!(matches!(native_terminal(&event), Some(Err(_))), "{event}");
        }
    }

    #[test]
    fn native_first_terminal_error_detection_frames_crlf_before_joining_data() {
        for kind in ["error", "response.failed"] {
            let payload = format!("data: {{\"type\":\"response.output_text.delta\"}}\r\n\r\ndata: {{\"type\":\r\ndata: \"{kind}\"}}\r\n\r\n");
            assert!(contains_error_event(payload.as_bytes()), "{kind}");
        }
    }

    #[test]
    fn wire_accounting_first_terminal_wins_even_on_partial_or_multiline_usage() {
        for kind in [
            "response.completed",
            "response.failed",
            "response.incomplete",
        ] {
            let mut observer = UsageObserver::default();
            let first = format!("data: {{\"type\":\"{kind}\",\ndata: \"response\":{{\"usage\":{{\"output_tokens\":7}}}}}}");
            observer.observe(&first);
            observer.observe(r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":99,"output_tokens":99}}}"#);
            assert_eq!(
                observer.finish(),
                StreamUsage {
                    output_tokens: Some(7),
                    ..Default::default()
                },
                "{kind}"
            );
        }
    }

    #[test]
    fn native_responses_usage_treats_cache_writes_as_part_of_input() {
        // `run --codex` passthrough: OpenAI's `cached_tokens` and
        // `cache_write_tokens` are both subsets of `input_tokens`, so fresh
        // input is what is left after both, and the writes are cache
        // creation (they were dropped before).
        let event = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":12000,\"input_tokens_details\":{\"cached_tokens\":4000,\"cache_write_tokens\":7000},\"output_tokens\":10}}}";
        assert_eq!(
            extract_usage(event),
            Some(StreamUsage {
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
            })
        );
        // No write field: unchanged behaviour (creation unavailable).
        let event = "data: {\"type\":\"response.failed\",\"response\":{\"usage\":{\"input_tokens\":50,\"input_tokens_details\":{\"cached_tokens\":20},\"output_tokens\":3}}}";
        assert_eq!(
            extract_usage(event),
            Some(StreamUsage {
                input_tokens: Some(30),
                output_tokens: Some(3),
                cache_read_input_tokens: Some(20),
                cache_creation_input_tokens: None,
                cache_creation_extended: None,
                web_search_requests: None,
                sub_usage: Vec::new(),
                served_model: None,
                unbilled_refusal: false,
                served_fast: None,
                us_inference: false,
                sub_speeds: Vec::new(),
            })
        );
    }

    #[test]
    fn usage_accumulates() {
        let mut total = StreamUsage::default();
        total.add(StreamUsage {
            input_tokens: Some(10),
            output_tokens: None,
            cache_read_input_tokens: Some(5),
            cache_creation_input_tokens: None,
            cache_creation_extended: None,
            web_search_requests: None,
            sub_usage: Vec::new(),
            served_model: None,
            unbilled_refusal: false,
            served_fast: None,
            us_inference: false,
            sub_speeds: Vec::new(),
        });
        total.add(StreamUsage {
            input_tokens: None,
            output_tokens: Some(7),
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
        });
        assert_eq!(
            total,
            StreamUsage {
                input_tokens: Some(10),
                output_tokens: Some(7),
                // cache_read carried from the first observation; cache_creation
                // never reported → stays unavailable.
                cache_read_input_tokens: Some(5),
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
    fn add_opt_is_present_iff_either_side_is() {
        assert_eq!(add_opt(None, None), None);
        assert_eq!(add_opt(Some(3), None), Some(3));
        assert_eq!(add_opt(None, Some(4)), Some(4));
        assert_eq!(add_opt(Some(3), Some(4)), Some(7));
    }
    fn tokens(input: u64, output: u64, read: Option<u64>, write: Option<u64>) -> TokenCounts {
        TokenCounts {
            missing: Default::default(),
            input,
            output,
            cache_read: read,
            cache_creation: write,
            cache_creation_extended: None,
            web_search_requests: None,
        }
    }

    /// The advisor-tool example from platform.claude.com/docs/en/agents-and-
    /// tools/tool-use/advisor-tool ("Usage and billing", read 2026-11-11), as
    /// the final `message_delta` that carries it on a stream.
    const ADVISOR_DELTA: &str = r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1760,"cache_read_input_tokens":412,"cache_creation_input_tokens":0,"output_tokens":531,"iterations":[{"type":"message","input_tokens":412,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":89},{"type":"advisor_message","model":"claude-opus-5-5","input_tokens":823,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1612},{"type":"message","input_tokens":1348,"cache_read_input_tokens":412,"cache_creation_input_tokens":0,"output_tokens":442}]}}"#;

    #[test]
    fn advisor_iteration_is_sub_usage_and_the_top_level_is_unchanged() {
        let mut observer = UsageObserver::default();
        observer.observe(MESSAGE_START);
        observer.observe(ADVISOR_DELTA);
        let usage = observer.finish();
        // The top-level counters are the executor's.
        assert_eq!(usage.input_tokens, Some(1760));
        assert_eq!(usage.output_tokens, Some(531));
        assert_eq!(usage.cache_read_input_tokens, Some(412));
        assert_eq!(usage.cache_creation_input_tokens, Some(0));
        // The advisor is not in them: it rides along under its own model.
        assert_eq!(
            usage.sub_usage,
            vec![SubUsage {
                model: Some("claude-opus-5-5".into()),
                tokens: tokens(823, 1612, Some(0), Some(0)),
                price_class: crate::pricing::PriceClass::STANDARD,
            }]
        );
        assert_eq!(usage.served_model, None, "no fallback served this turn");
    }

    #[test]
    fn compaction_iteration_names_no_model_and_message_entries_are_covered() {
        // build-with-claude/compaction-threshold ("Understanding usage",
        // read 2026-11-11): top-level = the non-compaction iterations.
        let usage = serde_json::json!({
            "input_tokens": 23000, "output_tokens": 1000,
            "iterations": [
                {"type": "compaction", "input_tokens": 180000, "output_tokens": 3500},
                {"type": "message", "input_tokens": 23000, "output_tokens": 1000},
            ],
        });
        assert_eq!(
            uncounted_iterations(&usage, &[]),
            Some(vec![SubUsage {
                model: None,
                tokens: tokens(180_000, 3_500, None, None),
                price_class: crate::pricing::PriceClass::STANDARD,
            }])
        );
        // Every response carries `iterations` once the beta is on; without a
        // compaction nothing is extra.
        let plain = serde_json::json!({"iterations": [
            {"type": "message", "input_tokens": 5, "output_tokens": 1}]});
        assert_eq!(uncounted_iterations(&plain, &[]), Some(Vec::new()));
        assert_eq!(
            uncounted_iterations(&serde_json::json!({"input_tokens": 5}), &[]),
            None
        );
    }

    /// The doc's fallback example (refusals-and-fallback, read 2026-11-11):
    /// `claude-fable-5` declined before any output, `claude-opus-4-8` served.
    fn fallback_usage(declined_output: u64) -> serde_json::Value {
        serde_json::json!({
            "input_tokens": 412, "output_tokens": 264,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
            "iterations": [
                {"type": "message", "model": "claude-fable-5", "input_tokens": 535,
                 "output_tokens": declined_output, "cache_read_input_tokens": 0,
                 "cache_creation_input_tokens": 0},
                {"type": "fallback_message", "model": "claude-opus-4-8", "input_tokens": 412,
                 "output_tokens": 264, "cache_read_input_tokens": 0,
                 "cache_creation_input_tokens": 0},
            ],
        })
    }

    fn hop(from: Option<&str>, category: Option<&str>) -> FallbackHop {
        FallbackHop {
            from_model: from.map(str::to_string),
            to_model: Some("claude-opus-4-8".into()),
            category: category.map(str::to_string),
        }
    }

    #[test]
    fn a_declined_fallback_attempt_is_booked_only_when_anthropic_bills_it() {
        // "How refusals are billed": a refusal before any output is billed
        // only for the bio / frontier_llm / reasoning_extraction categories;
        // a mid-stream one (it streamed output) always. The served attempt
        // (`fallback_message`) is the top level and never extra.
        let declined = |output: u64| {
            Some(vec![SubUsage {
                model: Some("claude-fable-5".into()),
                tokens: tokens(535, output, Some(0), Some(0)),
                price_class: crate::pricing::PriceClass::STANDARD,
            }])
        };
        let pre_output = fallback_usage(0);
        assert_eq!(
            uncounted_iterations(&pre_output, &[hop(Some("claude-fable-5"), Some("cyber"))]),
            Some(Vec::new()),
            "cyber before any output is not billed"
        );
        assert_eq!(
            uncounted_iterations(&pre_output, &[hop(Some("claude-fable-5"), None)]),
            Some(Vec::new()),
            "a null category is not billed"
        );
        for category in BILLED_REFUSAL_CATEGORIES {
            assert_eq!(
                uncounted_iterations(&pre_output, &[hop(Some("claude-fable-5"), Some(category))]),
                declined(0),
                "{category}"
            );
        }
        // Paired by position when the one hop and the one attempt cannot be
        // matched by model (an alias echoed in `from.model`).
        assert_eq!(
            uncounted_iterations(&pre_output, &[hop(Some("fable-alias"), Some("bio"))]),
            declined(0)
        );
        // No category seen at all: only output decides.
        assert_eq!(uncounted_iterations(&pre_output, &[]), Some(Vec::new()));
        let mid_stream = fallback_usage(120);
        assert_eq!(
            uncounted_iterations(&mid_stream, &[hop(Some("claude-fable-5"), Some("cyber"))]),
            declined(120),
            "a mid-stream refusal bills its input and the output already streamed"
        );
        assert_eq!(uncounted_iterations(&mid_stream, &[]), declined(120));
    }

    #[test]
    fn a_fallback_served_turn_is_booked_under_the_model_that_served_it() {
        // "The top-level model field reports the model that produced the
        // returned message". A mid-output decline: message_start still names
        // the requested model, so the served one comes from the
        // `fallback_message` entry (and the `fallback` block's `to.model`).
        let start = r#"data: {"type":"message_start","message":{"model":"claude-fable-5","usage":{"input_tokens":535,"output_tokens":1}}}"#;
        let block = r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"fallback","from":{"model":"claude-fable-5"},"to":{"model":"claude-opus-4-8"},"trigger":{"type":"refusal","category":"cyber"}}}"#;
        let delta = format!(
            "data: {}",
            serde_json::json!({"type": "message_delta", "usage": fallback_usage(120)})
        );
        let mut observer = UsageObserver::default();
        for event in [start, block, delta.as_str()] {
            observer.observe(event);
        }
        let usage = observer.finish();
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (Some(412), Some(264))
        );
        assert_eq!(usage.served_model.as_deref(), Some("claude-opus-4-8"));
        assert_eq!(
            usage.sub_usage,
            vec![SubUsage {
                model: Some("claude-fable-5".into()),
                tokens: tokens(535, 120, Some(0), Some(0)),
                price_class: crate::pricing::PriceClass::STANDARD,
            }]
        );
        // The reported model is the fallback when nothing better names it.
        assert_eq!(
            fallback_served_model(
                &serde_json::json!({"iterations": [{"type": "fallback_message", "input_tokens": 1}]}),
                &[],
                Some("claude-opus-4-8"),
            )
            .as_deref(),
            Some("claude-opus-4-8")
        );
        // A turn the requested model served keeps its attribution.
        assert_eq!(
            fallback_served_model(
                &serde_json::json!({"iterations": [{"type": "message", "input_tokens": 1}]}),
                &[],
                Some("claude-fable-5"),
            ),
            None
        );
        assert_eq!(
            fallback_served_model(&serde_json::Value::Null, &[], Some("m")),
            None
        );
    }

    #[test]
    fn a_fallback_stream_takes_its_extended_writes_from_the_serving_attempt_too() {
        // The top level of a fallback-served turn is the `fallback_message`
        // entry, its TTL split included: message_start's split belongs to
        // the declining attempt and must not ride along.
        let start = r#"data: {"type":"message_start","message":{"model":"claude-opus-4-8","usage":{"input_tokens":535,"cache_creation_input_tokens":900,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":900},"output_tokens":1}}}"#;
        let delta = |served: &str| {
            format!(
                r#"data: {{"type":"message_delta","usage":{{"output_tokens":264,"iterations":[{{"type":"message","model":"claude-fable-5","input_tokens":535,"cache_creation_input_tokens":900,"cache_creation":{{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":900}},"output_tokens":0}},{{"type":"fallback_message","model":"claude-opus-4-8","input_tokens":412,{served}"output_tokens":264}}]}}}}"#
            )
        };
        let run = |served: &str| {
            let mut observer = UsageObserver::default();
            observer.observe(start);
            observer.observe(&delta(served));
            observer.finish()
        };
        let usage = run(
            r#""cache_creation_input_tokens":300,"cache_creation":{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":200},"#,
        );
        assert_eq!(
            (
                usage.cache_creation_input_tokens,
                usage.cache_creation_extended
            ),
            (Some(300), Some(200)),
            "the serving attempt's split"
        );
        let usage = run(r#""cache_creation_input_tokens":300,"#);
        assert_eq!(
            (
                usage.cache_creation_input_tokens,
                usage.cache_creation_extended
            ),
            (Some(300), None),
            "no split on the serving attempt: none, not the declined one's"
        );
    }

    #[test]
    fn a_fallback_stream_takes_its_top_level_counters_from_the_serving_attempt() {
        // A pre-output decline: message_start carries the DECLINING model's
        // usage and the final message_delta omits `input_tokens`. The doc
        // guarantees top-level == the `fallback_message` entry, so the four
        // counters come from it — the declining model's input must not stay
        // in the top level (it would be priced under the serving model AND
        // again as a sub-usage).
        let start = r#"data: {"type":"message_start","message":{"model":"claude-opus-4-8","usage":{"input_tokens":535,"cache_read_input_tokens":40,"output_tokens":1}}}"#;
        let block = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"fallback","from":{"model":"claude-fable-5"},"to":{"model":"claude-opus-4-8"},"trigger":{"type":"refusal","category":"bio"}}}"#;
        let delta = r#"data: {"type":"message_delta","usage":{"output_tokens":264,"iterations":[{"type":"message","model":"claude-fable-5","input_tokens":535,"cache_read_input_tokens":40,"output_tokens":0},{"type":"fallback_message","model":"claude-opus-4-8","input_tokens":412,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":264}]}}"#;
        let mut observer = UsageObserver::default();
        for event in [start, block, delta] {
            observer.observe(event);
        }
        let usage = observer.finish();
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_input_tokens,
                usage.cache_creation_input_tokens
            ),
            (Some(412), Some(264), Some(0), Some(0)),
            "the serving attempt's counters, not message_start's"
        );
        assert_eq!(usage.served_model.as_deref(), Some("claude-opus-4-8"));
        assert_eq!(
            usage.sub_usage,
            vec![SubUsage {
                model: Some("claude-fable-5".into()),
                tokens: tokens(535, 0, Some(40), None),
                price_class: crate::pricing::PriceClass::STANDARD,
            }],
            "the billed (bio) declined attempt, once"
        );
    }

    #[test]
    fn unknown_iteration_types_count_and_empty_or_untyped_entries_do_not() {
        let usage = serde_json::json!({"iterations": [
            {"type": "message", "input_tokens": 9, "output_tokens": 9},
            {"type": "some_future_kind", "model": "claude-x", "input_tokens": 7, "output_tokens": 3},
            {"type": "advisor_message", "model": "claude-y", "input_tokens": 0, "output_tokens": 0},
            {"input_tokens": 4, "output_tokens": 4},
        ]});
        assert_eq!(
            uncounted_iterations(&usage, &[]),
            Some(vec![SubUsage {
                model: Some("claude-x".into()),
                tokens: tokens(7, 3, None, None),
                price_class: crate::pricing::PriceClass::STANDARD,
            }])
        );
    }

    #[test]
    fn iteration_snapshots_replace_each_other_and_survive_a_later_delta_without_them() {
        let start = r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1,"iterations":[{"type":"compaction","input_tokens":100,"output_tokens":10}]}}}"#;
        let delta = r#"data: {"type":"message_delta","usage":{"output_tokens":20,"iterations":[{"type":"compaction","input_tokens":100,"output_tokens":10},{"type":"advisor_message","model":"claude-z","input_tokens":30,"output_tokens":3},{"type":"message","input_tokens":10,"output_tokens":20}]}}"#;
        let late = r#"data: {"type":"message_delta","usage":{"output_tokens":21}}"#;
        let mut seeded = UsageObserver::default();
        seeded.observe(start);
        assert_eq!(seeded.finish().sub_usage.len(), 1, "message_start seeds");
        let mut observer = UsageObserver::default();
        for event in [start, delta, late] {
            observer.observe(event);
        }
        let usage = observer.finish();
        assert_eq!(
            usage.sub_usage,
            vec![
                SubUsage {
                    model: None,
                    tokens: tokens(100, 10, None, None),
                    price_class: crate::pricing::PriceClass::STANDARD,
                },
                SubUsage {
                    model: Some("claude-z".into()),
                    tokens: tokens(30, 3, None, None),
                    price_class: crate::pricing::PriceClass::STANDARD,
                },
            ],
            "the cumulative array replaces the earlier one, never doubles it"
        );
        assert_eq!(usage.output_tokens, Some(21));
    }

    #[test]
    fn sdk_internal_round_totals_replace_initial_usage() {
        let mut observer = UsageObserver::default();
        observer.observe(MESSAGE_START);
        observer.observe("data: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":50,\"output_tokens\":12,\"cache_read_input_tokens\":20}}");
        let usage = observer.finish();
        assert_eq!(usage.input_tokens, Some(50));
        assert_eq!(usage.output_tokens, Some(12));
        assert_eq!(usage.cache_read_input_tokens, Some(20));
    }

    /// The "1-hour cache duration" response example of
    /// platform.claude.com/docs/en/build-with-claude/prompt-caching (read
    /// 2026-11-11): `cache_creation_input_tokens` is the sum of the
    /// `cache_creation` object, 100 of the 248 written tokens at the 1h TTL.
    const SPLIT_START: &str = r#"event: message_start
data: {"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":2048,"cache_read_input_tokens":1800,"cache_creation_input_tokens":248,"cache_creation":{"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":100},"output_tokens":1}}}"#;

    #[test]
    fn the_extended_ttl_write_subset_is_read_from_message_start_and_delta() {
        let mut observer = UsageObserver::default();
        observer.observe(SPLIT_START);
        let started = observer.finish();
        assert_eq!(started.cache_creation_input_tokens, Some(248));
        assert_eq!(
            started.cache_creation_extended,
            Some(100),
            "message_start carries the 1h subset"
        );
        // `message_delta` counters are cumulative and replace the start's;
        // the split goes with its total (the SDK bridge's summed rounds).
        let delta = r#"data: {"type":"message_delta","usage":{"output_tokens":9,"cache_creation_input_tokens":548,"cache_creation":{"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":400}}}"#;
        let mut observer = UsageObserver::default();
        observer.observe(SPLIT_START);
        observer.observe(delta);
        let usage = observer.finish();
        assert_eq!(
            (
                usage.cache_creation_input_tokens,
                usage.cache_creation_extended
            ),
            (Some(548), Some(400)),
            "the delta's split replaces the start's, never adds to it"
        );
        // A delta without a split keeps the start's.
        let mut observer = UsageObserver::default();
        observer.observe(SPLIT_START);
        observer.observe(r#"data: {"type":"message_delta","usage":{"output_tokens":9}}"#);
        assert_eq!(observer.finish().cache_creation_extended, Some(100));
        // No split at all: unknown, not zero.
        let mut observer = UsageObserver::default();
        observer.observe(MESSAGE_START);
        assert_eq!(observer.finish().cache_creation_extended, None);
    }

    #[test]
    fn a_malformed_split_is_clamped_to_the_total() {
        let start = r#"data: {"type":"message_start","message":{"usage":{"input_tokens":1,"cache_creation_input_tokens":10,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":99}}}}"#;
        let usage = extract_usage(start).expect("usage");
        assert_eq!(
            (
                usage.cache_creation_input_tokens,
                usage.cache_creation_extended
            ),
            (Some(10), Some(10))
        );
        // A delta that lowers the total below an earlier split re-clamps.
        let mut observer = UsageObserver::default();
        observer.observe(SPLIT_START);
        observer.observe(
            r#"data: {"type":"message_delta","usage":{"output_tokens":1,"cache_creation_input_tokens":50}}"#,
        );
        let usage = observer.finish();
        assert_eq!(
            (
                usage.cache_creation_input_tokens,
                usage.cache_creation_extended
            ),
            (Some(50), Some(50))
        );
    }

    #[test]
    fn native_responses_usage_reads_the_12h_write_subset() {
        // The worked example of developers.openai.com/api/docs/guides/
        // prompt-caching (read 2026-11-11): 12,000 input, 4,000 cached,
        // 7,000 written — 3,000 at 30m and 4,000 at 12h
        // (`input_tokens_details.cache_write_tokens_details.ttl_12h_tokens`).
        let event = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":12000,\"input_tokens_details\":{\"cached_tokens\":4000,\"cache_write_tokens\":7000,\"cache_write_tokens_details\":{\"ttl_30m_tokens\":3000,\"ttl_12h_tokens\":4000}},\"output_tokens\":10}}}";
        let usage = extract_usage(event).expect("usage");
        assert_eq!(usage.input_tokens, Some(1_000));
        assert_eq!(usage.cache_creation_input_tokens, Some(7_000));
        assert_eq!(usage.cache_creation_extended, Some(4_000));
    }

    #[test]
    fn web_search_requests_are_read_and_cumulative_deltas_replace_them() {
        // platform.claude.com/docs/en/about-claude/pricing ("Web search
        // tool", read 2026-11-11): `usage.server_tool_use.web_search_requests`.
        let start = r#"data: {"type":"message_start","message":{"usage":{"input_tokens":105,"output_tokens":1,"server_tool_use":{"web_search_requests":1}}}}"#;
        let delta = r#"data: {"type":"message_delta","usage":{"output_tokens":6039,"server_tool_use":{"web_search_requests":2}}}"#;
        let mut observer = UsageObserver::default();
        observer.observe(start);
        assert_eq!(observer.finish().web_search_requests, Some(1));
        let mut observer = UsageObserver::default();
        observer.observe(start);
        observer.observe(delta);
        assert_eq!(
            observer.finish().web_search_requests,
            Some(2),
            "the cumulative delta replaces the start's count"
        );
        let mut observer = UsageObserver::default();
        observer.observe(MESSAGE_START);
        assert_eq!(observer.finish().web_search_requests, None);
    }

    #[test]
    fn a_sub_usage_carries_its_own_extended_writes() {
        // prompt-caching: the `cache_creation` object also sits inside each
        // `iterations` entry.
        let usage = serde_json::json!({"iterations": [
            {"type": "message", "input_tokens": 9, "output_tokens": 9},
            {"type": "advisor_message", "model": "claude-opus-5-5", "input_tokens": 7,
             "output_tokens": 3, "cache_creation_input_tokens": 500,
             "cache_creation": {"ephemeral_5m_input_tokens": 200, "ephemeral_1h_input_tokens": 300}},
        ]});
        let subs = uncounted_iterations(&usage, &[]).expect("iterations");
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].tokens.cache_creation, Some(500));
        assert_eq!(subs[0].tokens.cache_creation_extended, Some(300));
    }

    /// #283: an Anthropic refusal before any output is not billed unless its
    /// `stop_details.category` is billed ("How refusals are billed",
    /// build-with-claude/refusals-and-fallback, read 2026-11-11); a refusal
    /// after streamed output keeps its price. The tokens stay recorded.
    #[test]
    fn a_refusal_before_any_output_in_an_unbilled_category_is_marked() {
        let start = r#"event: message_start
data: {"type":"message_start","message":{"model":"claude-fable-5-2","usage":{"input_tokens":412,"cache_read_input_tokens":100,"output_tokens":0}}}"#
            .to_string();
        let refusal = |category: &str, output: u64| {
            format!(
                r#"event: message_delta
data: {{"type":"message_delta","delta":{{"stop_reason":"refusal","stop_sequence":null,"stop_details":{{"type":"refusal","category":{category},"explanation":null}}}},"usage":{{"output_tokens":{output}}}}}"#
            )
        };
        let text = r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Sure"}}"#
            .to_string();
        let run = |events: &[String]| {
            let mut observer = UsageObserver::default();
            for event in events {
                observer.observe(event);
            }
            observer.finish()
        };
        for category in [r#""cyber""#, r#""general_harms""#, "null"] {
            let usage = run(&[start.clone(), refusal(category, 0)]);
            assert!(usage.unbilled_refusal, "{category}");
            assert_eq!(
                (usage.input_tokens, usage.cache_read_input_tokens),
                (Some(412), Some(100)),
                "the tokens stay visible"
            );
        }
        for category in BILLED_REFUSAL_CATEGORIES {
            let usage = run(&[start.clone(), refusal(&format!("\"{category}\""), 0)]);
            assert!(!usage.unbilled_refusal, "{category} is billed");
        }
        // Mid-stream: output came first, so it bills like any request.
        assert!(!run(&[start.clone(), text.clone(), refusal(r#""cyber""#, 25)]).unbilled_refusal);
        assert!(!run(&[start.clone(), text, refusal(r#""cyber""#, 0)]).unbilled_refusal);
        let end = r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}"#
            .to_string();
        assert!(!run(&[start, end]).unbilled_refusal);
    }

    /// #283 review: the refusal rule applies to the attempt whose counters
    /// the request is priced on. A first attempt that streamed text and then
    /// declined hands over to a fallback model (a `fallback` block); when
    /// that final attempt refuses before any output in an unbilled category,
    /// the request's top-level counters (its `fallback_message` entry) are
    /// unbilled — the earlier attempt's text does not make them billed (the
    /// declined attempt itself is booked as a sub-usage, billed because it
    /// streamed output).
    #[test]
    fn the_refusal_rule_follows_the_attempt_the_counters_come_from() {
        let events = [
            r#"data: {"type":"message_start","message":{"model":"claude-fable-5-2","usage":{"input_tokens":900,"output_tokens":0}}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Here is"}}"#,
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"fallback","from":{"model":"claude-fable-5-2"},"to":{"model":"claude-opus-5-5"},"trigger":{"type":"refusal","category":"cyber"}}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber"}},"usage":{"output_tokens":0,"iterations":[{"type":"message","model":"claude-fable-5-2","input_tokens":900,"output_tokens":5},{"type":"fallback_message","model":"claude-opus-5-5","input_tokens":950,"output_tokens":0}]}}"#,
        ];
        let mut observer = UsageObserver::default();
        for event in events {
            observer.observe(event);
        }
        let usage = observer.finish();
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (Some(950), Some(0))
        );
        assert!(usage.unbilled_refusal, "{usage:?}");
        assert_eq!(usage.sub_usage.len(), 1, "the declined attempt is billed");
        // Text the FINAL attempt streamed still makes it billed.
        let mut observer = UsageObserver::default();
        for event in [events[0], events[2], events[1], events[3]] {
            observer.observe(event);
        }
        assert!(!observer.finish().unbilled_refusal);
    }

    /// Claude fast mode and US-only inference are read from the SERVED
    /// usage: "The response `usage` object includes a `speed` field ...
    /// either "fast" or "standard"" (build-with-claude/fast-mode) and "an
    /// `inference_geo` field indicating where inference ran"
    /// (manage-claude/data-residency), both read 2026-11-12.
    #[test]
    fn the_served_speed_and_inference_geo_are_read_from_the_usage() {
        let run = |events: &[&str]| {
            let mut observer = UsageObserver::default();
            for event in events {
                observer.observe(event);
            }
            observer.finish()
        };
        let usage = run(&[
            r#"data: {"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":10,"output_tokens":0,"speed":"fast","inference_geo":"us"}}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
        ]);
        assert_eq!((usage.served_fast, usage.us_inference), (Some(true), true));
        let usage = run(&[
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":0}}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5,"speed":"standard","inference_geo":"global"}}"#,
        ]);
        assert_eq!(
            (usage.served_fast, usage.us_inference),
            (Some(false), false)
        );
        let usage = run(&[
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":0}}}"#,
        ]);
        assert_eq!((usage.served_fast, usage.us_inference), (None, false));
    }

    /// The codex backend does NOT report the tier that served a request: on
    /// this machine's raw-io capture (2026-09-08 and 2026-09-10, 3,272
    /// requests sent with `service_tier: "priority"`) every
    /// `response.completed` / `response.failed` said `"default"` and every
    /// `response.created` `"auto"`, unlike the OpenAI API's documented echo.
    /// So the native passthrough never lets a response tier override the
    /// requested one (`served_fast` stays `None`).
    #[test]
    fn the_native_responses_passthrough_ignores_the_codex_service_tier() {
        let completed = |tier: &str| {
            format!(
                r#"data: {{"type":"response.completed","response":{{"service_tier":{tier},"usage":{{"input_tokens":10,"output_tokens":2}}}}}}"#
            )
        };
        for tier in [r#""priority""#, r#""default""#, r#""auto""#, "null"] {
            let mut observer = UsageObserver::default();
            observer.observe(&completed(tier));
            assert_eq!(observer.finish().served_fast, None, "{tier}");
        }
    }
}
