//! `ActivityEvent` — the proxy→TUI activity feed contract.
//!
//! The TUI owns this type (re-exported as `crate::tui::ActivityEvent`); the
//! proxy holds the `tokio::sync::mpsc::Sender<ActivityEvent>` side and emits
//! one event per observable happening. Senders should use `try_send` and drop
//! the event on a full channel — the dashboard is best-effort observability
//! and must never backpressure the request path.

use std::time::Duration;

/// Client-facing protocol, independent of the selected backend/model.
/// Missing persisted fields predate the OpenAI endpoint and are Anthropic.
/// Wire names: `anthropic`, `open_ai`, `google`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Endpoint {
    /// Anthropic Messages (`/v1/messages`, Claude Code).
    #[default]
    Anthropic,
    /// OpenAI Responses (`/v1/responses`, Codex CLI).
    OpenAi,
    /// Google Gemini API (`/v1beta/models/…`, the Antigravity CLI `agy`).
    Google,
}

/// Which input and output counters could not be confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct MissingCounts {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub input: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output: bool,
}

impl MissingCounts {
    pub(crate) const BOTH: Self = Self {
        input: true,
        output: true,
    };

    /// Candidate gaps only for legacy records without coverage evidence.
    pub(crate) fn zero_sides(input: u64, output: u64) -> Self {
        Self {
            input: input == 0,
            output: output == 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.input && !self.output
    }

    /// Across independent requests, a later measurement cannot fill an older gap.
    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            input: self.input || other.input,
            output: self.output || other.output,
        }
    }
}

/// Input/output token counts for one completed request, when the upstream
/// response carried usage. `input`/`output` are the fresh (non-cached) prompt
/// and completion counts; the optional cache counters feed the model-usage
/// rows and are `None` when the upstream did not report them (distinct from an
/// explicit `Some(0)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct TokenCounts {
    #[serde(default, skip_serializing_if = "MissingCounts::is_empty")]
    pub missing: MissingCounts,
    pub input: u64,
    pub output: u64,
    pub cache_read: Option<u64>,
    pub cache_creation: Option<u64>,
    /// The extended-TTL SUBSET of `cache_creation` (#278): Anthropic 1-hour
    /// writes (`usage.cache_creation.ephemeral_1h_input_tokens`) or OpenAI
    /// 12-hour writes (`input_tokens_details.cache_write_tokens_details.
    /// ttl_12h_tokens`), clamped to `cache_creation`. The short-TTL part is
    /// `cache_creation - cache_creation_extended`. `None` = the upstream sent
    /// no TTL split; such writes are priced at the short-TTL rate, exactly as
    /// before the split was recorded. Never counted on its own in
    /// [`Self::total`]. Absent from `activity.jsonl` when `None`, so older
    /// lines load (and re-serialize) unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_extended: Option<u64>,
    /// Anthropic server-side web searches the request ran
    /// (`usage.server_tool_use.web_search_requests`, #278), billed per
    /// search on top of the tokens. Not a token count. `None` = not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search_requests: Option<u64>,
}

impl TokenCounts {
    pub(crate) fn measured(input: Option<u64>, output: Option<u64>) -> Self {
        Self {
            input: input.unwrap_or(0),
            output: output.unwrap_or(0),
            missing: MissingCounts {
                input: input.is_none(),
                output: output.is_none(),
            },
            ..Self::default()
        }
    }

    /// Full context size for the single-number activity display: fresh input +
    /// cache reads + cache writes + output. Including the cached portion is
    /// essential — `input` is the FRESH (non-cached) prompt only, so when codex
    /// caching kicks in the cached tokens move out of `input` into `cache_read`.
    /// Summing only `input + output` therefore makes the displayed number DROP
    /// between turns even though the conversation GREW (e.g. 182,905 → 156,795
    /// when 26,624 tokens got cached). Cached tokens are real context that still
    /// fills the window, so the displayed size must count them.
    pub fn total(self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read.unwrap_or(0))
            .saturating_add(self.cache_creation.unwrap_or(0))
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.total() == 0 && self.web_search_requests.unwrap_or(0) == 0
    }

    /// Counter-wise saturating sum; an optional counter is present iff
    /// either side reported it.
    pub fn saturating_add(self, other: TokenCounts) -> TokenCounts {
        let add = crate::proxy::sse::add_opt;
        TokenCounts {
            missing: self.missing.union(other.missing),
            input: self.input.saturating_add(other.input),
            output: self.output.saturating_add(other.output),
            cache_read: add(self.cache_read, other.cache_read),
            cache_creation: add(self.cache_creation, other.cache_creation),
            cache_creation_extended: add(
                self.cache_creation_extended,
                other.cache_creation_extended,
            ),
            web_search_requests: add(self.web_search_requests, other.web_search_requests),
        }
    }

    /// Counter-wise saturating difference `self - other` (removing a part
    /// from the total it was folded into); an optional counter stays as
    /// absent or present as it is in `self`.
    pub fn saturating_sub(self, other: TokenCounts) -> TokenCounts {
        let sub = |a: Option<u64>, b: Option<u64>| a.map(|a| a.saturating_sub(b.unwrap_or(0)));
        TokenCounts {
            // Subtraction alone cannot identify which request lacked a counter.
            missing: self.missing,
            input: self.input.saturating_sub(other.input),
            output: self.output.saturating_sub(other.output),
            cache_read: sub(self.cache_read, other.cache_read),
            cache_creation: sub(self.cache_creation, other.cache_creation),
            cache_creation_extended: sub(
                self.cache_creation_extended,
                other.cache_creation_extended,
            ),
            web_search_requests: sub(self.web_search_requests, other.web_search_requests),
        }
    }
}

/// Tokens one request spent on a sub-inference that its top-level `tokens`
/// leave out and that is billed at its OWN model's rates: an Anthropic
/// `usage.iterations` entry such as an advisor call, a context compaction or
/// a declined fallback hop ([`crate::proxy::sse::uncounted_iterations_with_speeds`]).
/// Folded into that model's token/cost rows; never counted as a request.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubUsage {
    /// The model the sub-inference ran on, when the upstream named it
    /// (advisor, fallback hops). `None` = the request's own model (e.g. a
    /// compaction iteration, which names no model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub tokens: TokenCounts,
    /// This sub-usage's own price class (#278), resolved from its own
    /// prompt and model when the request is recorded
    /// ([`crate::pricing::PriceClass::resolve`]). Absent (standard) on every
    /// line written before classes, and omitted when standard.
    #[serde(
        default,
        skip_serializing_if = "crate::pricing::PriceClass::is_standard"
    )]
    pub price_class: crate::pricing::PriceClass,
}

impl SubUsage {
    /// Every token of these sub-usages ([`TokenCounts::total`] summed) — what
    /// a per-request TOTAL token figure adds to the request's own total.
    pub fn total(sub_usage: &[SubUsage]) -> u64 {
        sub_usage
            .iter()
            .fold(0, |sum, sub| sum.saturating_add(sub.tokens.total()))
    }

    /// `(input, output)` of these sub-usages — for the per-account
    /// in/out token counters.
    pub fn input_output(sub_usage: &[SubUsage]) -> (u64, u64) {
        sub_usage.iter().fold((0, 0), |(i, o), sub| {
            (
                i.saturating_add(sub.tokens.input),
                o.saturating_add(sub.tokens.output),
            )
        })
    }
}

/// The recorded status of a request whose client hung up before it got an
/// answer. Nobody received it; the number is nginx's "client closed request".
pub const CLIENT_CLOSED_REQUEST: u16 = 499;

/// Whether a request with this status failed. One whose client hung up did
/// not: that says nothing about the providers.
pub(crate) fn is_failure(status: u16) -> bool {
    status >= 400 && status != CLIENT_CLOSED_REQUEST
}

/// One observable proxy/scheduler happening, rendered into the activity log.
///
/// `id` correlates the started → routed → finished lifecycle of a single
/// request (any per-process unique counter works; it never leaves the TUI).
/// `RequestFinished` repeats `method`/`path`/`account` so a finish whose
/// start was dropped (channel full, TUI attached late) still renders as a
/// complete log line.
// RequestFinished dwarfs the other variants by design: nearly every event IS
// a finish (starts/routes are thin), so boxing the common variant would trade
// one heap allocation per real event for slack in the rare ones — same
// reasoning as `CompletedBody`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityEvent {
    /// A client request was accepted; shows as in-flight (spinner) until the
    /// matching `RequestFinished` arrives.
    RequestStarted {
        id: u64,
        method: String,
        path: String,
        endpoint: Endpoint,
        /// Message-kind classification (TUI UI-6 item 1), so the in-flight row
        /// can render the same `kind` column as its eventual completed row and
        /// the columns line up. Emitted after the body is buffered + classified
        /// (mirrors `RequestFinished.kind`); `None` only when the body never
        /// parsed. See the finish doc above: a start dropped before classify
        /// still renders complete off the `RequestFinished`.
        kind: Option<String>,
        /// Keyless per-client attribution identity (`metadata.user_id`),
        /// parsed at forward entry alongside `kind`, so the in-flight row can
        /// key the same derived session label as its eventual completed row.
        /// Mirrors `RequestFinished.user_id`; `None` when the body carried no
        /// identity (metered into the `unknown` bucket) or never parsed.
        user_id: Option<String>,
        /// Same display-only picker thread as RequestFinished.
        codex_session_id: Option<String>,
        /// KEYED tenant attribution id (`k-…` / `legacy` / `local`), decided
        /// before the request is forwarded, so the running row resolves the
        /// same client Name column as its completed row. Mirrors
        /// `RequestFinished.tenant`.
        tenant: Option<String>,
        /// Cleaned excerpt of the newest human-relevant input, available as
        /// soon as the body is classified, so the running row shows the same
        /// input text as its completed row. Mirrors
        /// `RequestFinished.excerpt`.
        excerpt: Option<String>,
    },
    /// The scheduler leased an account for request `id`. Carries the served
    /// `(group, model, effort, fast)` identity decided at lease time so the
    /// dashboard can attribute in-flight requests to a model row — and render
    /// the same metadata badge as completed rows — before they finish.
    RequestRouted {
        id: u64,
        account: String,
        /// Backend group of the leased account (`"claude"`/`"codex"`), when
        /// routing attributed one.
        group: Option<String>,
        /// Served model: codex → the per-request resolved upstream model;
        /// claude → the inbound model string.
        model: Option<String>,
        /// Per-request effective reasoning effort (codex: resolved + clamped;
        /// claude: `output_config.effort` / thinking budget), when known.
        /// Mirrors the eventual `RequestFinished.effort`.
        effort: Option<String>,
        /// Whether codex fast mode is in effect for this request (always
        /// `false` for claude). Mirrors the eventual `RequestFinished.fast`.
        fast: bool,
        /// Pool of the lane the account was leased from (`shared`,
        /// `key:<id>` or a named pool; `.prd/28`). Mirrors the eventual
        /// `RequestFinished.pool`.
        pool: Option<String>,
    },
    /// Request `id` completed (any status, including upstream errors).
    RequestFinished {
        id: u64,
        method: String,
        path: String,
        endpoint: Endpoint,
        /// Account that served it; `None` if it failed before routing.
        account: Option<String>,
        /// Pool of the lane `account` was leased from (`shared`, `key:<id>`
        /// or a named pool; `.prd/28`). `None` whenever `account` is, and on
        /// replayed history persisted before the field existed.
        pool: Option<String>,
        /// HTTP status returned to the client.
        status: u16,
        duration: Duration,
        /// Tokens extracted from the response usage, when available — feeds
        /// the per-account in/out token totals.
        tokens: Option<TokenCounts>,
        /// Backend group that served it (`"claude"`/`"codex"`), when known.
        group: Option<String>,
        /// Model slug actually served (codex: the configured model; claude:
        /// the inbound model string), when known.
        model: Option<String>,
        /// Selected catalog id when it differs from the served model (e.g.
        /// Codex `[1m]`). Context lookup only, never a model accounting key.
        context_model: Option<String>,
        /// Injected Codex picker window; zero marks an unresolved explicit
        /// override, distinct from no picker hint (use the public catalog).
        codex_context_window: Option<u64>,
        /// Tenant-scoped picker thread for display only; never a metering identity.
        codex_session_id: Option<String>,
        /// Reasoning effort (codex: the PER-REQUEST effective effort that went
        /// upstream, after the clamp; claude: thinking budget like `"16k"`),
        /// when known.
        effort: Option<String>,
        /// Whether the request was served at the Fast tier: Claude's reported
        /// `usage.speed: "fast"`, else the requested codex fast mode
        /// (`service_tier: "priority"` on the request). The codex backend's
        /// response `service_tier` is not read: it reports "default" even for
        /// priority requests (raw-io, 3,272 priority requests on 2026-09-08
        /// and 2026-09-10). Claude requests without a reported speed record
        /// `Some(false)`, as do pre-routing failures. `None` ONLY for replayed history persisted
        /// before the field existed ("unknown" — never coerced to off, so
        /// legacy lines cannot pollute the fast=off statistics).
        fast: Option<bool>,
        /// Time to first successful upstream body chunk (TTFB), millis from
        /// request start. `None` on non-streaming relays, pre-body failures,
        /// and replayed history persisted before the field existed.
        ttfb_ms: Option<u64>,
        /// Time to the first streamed output delta — the first
        /// `content_block_delta` event (text/thinking/tool alike) observed on
        /// the downstream-normalized stream — millis from request start.
        /// NOT a model-internal "first token" claim: hidden reasoning may
        /// precede it (codex summaries), so throughput derived from it is
        /// labeled "estimated". `None` when the stream carried no content
        /// delta, on non-streaming relays, and on pre-field history.
        /// Baseline for both timing fields = the served attempt's upstream
        /// dispatch instant (never the client request start).
        ttft_ms: Option<u64>,
        /// Stream-side span from the first streamed output delta to the end
        /// of the upstream stream, millis. This is the "estimated" post-delta
        /// throughput denominator — measured purely on the stream, so it can
        /// never mix baselines with the request duration. `None` whenever
        /// `ttft_ms` is.
        gen_ms: Option<u64>,
        /// The upstream stream ABORTED mid-body (transport error after the
        /// headers). The recorded HTTP status is still what the client got
        /// (usually 200), so provider error accounting must read this flag —
        /// a mid-stream break is a provider failure a status filter would
        /// miss. Client disconnects do NOT set it.
        aborted: bool,
        /// Keyless per-client attribution identity (issue #32): the
        /// `metadata.user_id` parsed from the request body, when present
        /// (~98.9% of real requests). `None` requests are metered into the
        /// `unknown` bucket. This is purely for *counting* requests/tokens per
        /// client — it never gates the request and is not a credential.
        user_id: Option<String>,
        /// Message-kind classification (TUI UI-3 U1): a short stable token
        /// ("user" / "compact" / "security" / "count" / …) from
        /// [`crate::proxy::classify`], decided once at forward entry. `None`
        /// only for pre-classification failures (body never read).
        kind: Option<String>,
        /// Cleaned excerpt of the newest human-relevant input (bounded to
        /// [`crate::proxy::classify::EXCERPT_MAX_CHARS`]); `None` when the
        /// turn carried no text (tool-result-only) or the body never parsed.
        excerpt: Option<String>,
        /// KEYED tenant attribution id (multi-tenant #22): the stable id the
        /// auth gate resolved from the presented credential — a client-key id
        /// (`k-…`), `legacy` (shared proxy key), or `local` (keyless
        /// loopback). Distinct from `user_id` (keyless, body-derived).
        /// `None` ONLY for replayed history persisted before the field
        /// existed — displayed as `unknown`, never coerced into `local`.
        tenant: Option<String>,
        /// Sub-inferences billed under their own model that `tokens` leave
        /// out ([`SubUsage`]). Each folds into its model's token/cost rows
        /// and NONE of them is a request. Empty for every upstream that
        /// reports no `usage.iterations`, and on pre-field history.
        sub_usage: Vec<SubUsage>,
        /// The proxy marks non-inference, unbilled refusals and geography; the
        /// dashboard hub resolves the rest from the request's own facts when
        /// it records the request ([`crate::pricing::classify_finished`]),
        /// so the persisted line, the key-usage row and every aggregate
        /// carry the same class. Standard on replayed pre-field history.
        price_class: crate::pricing::PriceClass,
    },
    /// The scheduler committed a switch of the current account.
    AccountSwitched {
        /// `None` on the initial selection.
        from: Option<String>,
        to: String,
        /// Human-readable cause ("429 park", "7d threshold", …).
        reason: Option<String>,
    },
    /// An OAuth access token was refreshed for `account`.
    TokenRefreshed {
        account: String,
        /// New access-token expiry, epoch ms — lets the activity line show
        /// how much lifetime the refresh bought.
        expires_at_ms: u64,
    },
    /// The usage poller finished one poll attempt for `account` — feeds the
    /// dashboard's poller-health pane (last success age, backoff, next ETA).
    UsagePolled {
        account: String,
        /// Roster generation; stale completions cannot degrade a new login.
        generation: u64,
        /// Whether this attempt succeeded.
        ok: bool,
        /// Consecutive failures so far (0 after a success).
        consecutive_failures: u32,
        /// Delay until the next scheduled poll of this account.
        next_in: Duration,
    },
    /// Anything that went wrong and deserves operator eyes.
    Error {
        /// What was being attempted ("usage poll", "refresh", …).
        context: Option<String>,
        message: String,
    },
}

#[cfg(test)]
mod token_total_tests {
    use super::TokenCounts;
    #[test]
    fn total_counts_the_cached_context_so_it_does_not_drop_when_caching_kicks_in() {
        // Turn N: nothing cached yet — fresh 182586 + out 319.
        let a = TokenCounts {
            input: 182_586,
            output: 319,
            cache_read: Some(0),
            ..Default::default()
        };
        // Turn N+1: conversation GREW, 26624 of the prompt got cached → fresh drops,
        // but cache_read holds it. Real context = 183231 + 188 = 183419.
        let b = TokenCounts {
            input: 183_231 - 26_624,
            output: 188,
            cache_read: Some(26_624),
            ..Default::default()
        };
        assert_eq!(a.total(), 182_905);
        assert_eq!(
            b.total(),
            183_419,
            "must include cached context, not drop to 156795"
        );
        assert!(
            b.total() > a.total(),
            "displayed size must grow with the conversation, not shrink on a cache hit"
        );
    }
}
