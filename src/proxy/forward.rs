//! Request rewrite + upstream call + the error taxonomy
//! (`.prd/02-architecture.md` §Error taxonomy): 429 park/retry, 401
//! refresh-once, transient vs persistent failures.
//!
//! Deviations from the Node reference (`teamclaude src/server.js`), forced by
//! axum/reqwest reality — documented per the task contract:
//!
//! - **Transient errors** (connect refused/reset/timeout, upstream 5xx per
//!   the architecture table): Node destroys the client socket so the client
//!   retries. An axum handler cannot destroy the TCP socket; the closest
//!   faithful behavior is `502` + `Connection: close` — hyper closes the
//!   connection after the response and Claude Code's retry logic fires on
//!   the 5xx. (Node relays upstream 5xx bodies; the architecture table
//!   classifies 5xx as transient — the table wins here.)
//! - **429 handling** is split, unlike Node's wait-always: `retry-after ≤ 5s`
//!   waits and retries the SAME account (bounded); longer parks the account
//!   via `record_429` and retries on the next eligible account (Node has no
//!   scheduler to switch to; we do).
//! - `forward` owns lease acquisition (the retry loop needs to re-lease
//!   after a switch), so it takes the whole request instead of a pre-made
//!   lease.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::response::Response;
use bytes::Bytes;
use http::{header, HeaderMap, HeaderValue, Method, StatusCode};

use super::auto_classifier::Target;
use super::gemini_project::{self, GeminiProject};
use super::ingress;
use super::logging::{error_chain, BODY_LOG_LIMIT};
use super::progress;
use super::server::AppState;
use super::sse::{self, SseTransform as _};
use super::threads;
use super::uplink::{Priority, SendError};
use crate::catalog::PICKER_ROWS as CONTEXT_ROWS;
use crate::config::AccountCredential;
use crate::provider::{
    gemini, responses, responses_request, Provider, ProviderError, ProviderRequest,
};
use crate::routing::BackendGroup;
use crate::scheduler::select::{self, Decision};
use crate::scheduler::{
    affinity, headers as rl_headers, AccountFingerprint, AccountId, Lane, PoolId, PoolSnapshot,
    DEFAULT_HEURISTIC_COOLDOWN,
};
use crate::tui::{ActivityEvent, TokenCounts};

/// Hop-by-hop headers stripped from the client request before forwarding
/// (FR1; the set teamclaude strips).
pub const HOP_BY_HOP_HEADERS: [&str; 9] = [
    "host",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "proxy-authorization",
    "proxy-authenticate",
];

/// How the event of a request that got no answer begins. The proxy logs it
/// itself, with the request's number: the dashboard does not log it again.
pub(crate) const NO_ANSWER: &str = "transient error on";

/// 429s with `retry-after` at or under this wait on the SAME account.
const SAME_ACCOUNT_WAIT_MAX: Duration = Duration::from_secs(5);

/// Bound on same-account 429 waits per request.
const MAX_SAME_ACCOUNT_WAITS: u32 = 2;

/// OAuth tokens expiring within this window are refreshed before use.
const REFRESH_AHEAD_MS: u64 = 5 * 60 * 1000;

/// `retry-after` surfaced to the client when the pool is exhausted and no
/// reset is known (Node default).
const DEFAULT_CLIENT_RETRY_AFTER_SECS: u64 = 60;

/// When the pool is only cooldown-blocked and the soonest park expires within
/// this bound, wait it out inside the request instead of failing (issue #71
/// F5). Bounds each INDIVIDUAL grace park — longer recoveries belong to the
/// client's own retry (the transient 502 tells it to).
const MAX_EXHAUST_PARK: Duration = Duration::from_secs(3);

/// Total in-request grace-park budget (issue #71 F5, extended). A single park
/// proved insufficient under a multi-second org-level 429 burst (2026-07-10
/// incident: one fable-5 request swept all 8 claude accounts in ~5s, the one
/// 3s grace park woke into a still-parked pool, and the client saw 502 pairs).
/// Cooldowns free account by account, so riding out such a burst takes
/// CONSECUTIVE short parks; they accumulate up to this budget before the
/// request falls back to the deliberate transient 502 (unchanged semantics —
/// that 502 stays the terminal answer once waiting stops being cheap).
const EXHAUST_PARK_BUDGET: Duration = Duration::from_secs(20);

/// Grace-park policy for a cooldown-blocked pool (issue #71 F5 + budget):
/// park only while recovery is imminent (`min_expiry` within
/// [`MAX_EXHAUST_PARK`]) AND completing THIS park keeps the request within its
/// [`EXHAUST_PARK_BUDGET`]. The budget is a hard cap on TOTAL parked time, so
/// the check is pre-emptive: `already_parked + min_expiry` must fit. We refuse
/// (rather than clamp to the remaining budget) because `min_expiry` is the
/// soonest a cooldown lifts — a shorter sleep would wake into a still-locked
/// pool, pure waste that only delays the transient 502. Pure, so the budget
/// policy is unit-testable without a 20-second sleep.
fn should_park_exhausted(min_expiry: Duration, already_parked: Duration) -> bool {
    min_expiry <= MAX_EXHAUST_PARK && already_parked + min_expiry <= EXHAUST_PARK_BUDGET
}

/// Grace-park policy for a COMPLETED retry-after-less 429 sweep (2026-07-13T23:01Z
/// incident). A non-Fable burst never reaches the cooldown-blocked path above:
/// `heuristic_degraded_mode_in` keeps leasing through the Heuristic cooldowns the
/// sweep just recorded, so the pool never goes `Exhausted` and `should_park_
/// exhausted`'s trigger never fires — the request instead hammers all in-group
/// accounts 429→switch→429 with no sleep and 502s in seconds, while the upstream
/// burst clears ~20-30s later (measured: 1 opus-4-8 request, 8 accounts, 13 hops
/// in ~8s). Once the forward loop detects the completed sweep it paces for
/// [`sweep_park_duration`]: the full [`DEFAULT_HEURISTIC_COOLDOWN`] (the soonest
/// a heuristic park lifts) plus a clock margin.
/// Same budget philosophy as [`should_park_exhausted`]: park only while the
/// accumulated parked time stays within [`EXHAUST_PARK_BUDGET`], and REFUSE
/// (never clamp) past it — a shorter sleep would just wake into a still-bursting
/// pool. The check adds the full [`sweep_park_duration`] (the park actually
/// taken), not the bare cooldown: the budget is shared with the grace parks
/// above, so `already_parked` can sit anywhere and the cap must hold exactly.
/// Pure, so the budget cutoff is unit-testable without an 8-second sleep.
fn should_park_swept(already_parked: Duration) -> bool {
    already_parked + sweep_park_duration() <= EXHAUST_PARK_BUDGET
}

/// Extra time a completed-sweep park waits past the heuristic cooldown it is
/// pacing on (issue #199). The cooldown is recorded and checked on the WALL
/// clock (`cooldown_until = SystemTime::now() + DEFAULT_HEURISTIC_COOLDOWN`,
/// then `cooldown_until > SystemTime::now()` in the eligibility gate), but the
/// park sleeps on tokio's MONOTONIC clock. The two drift: on the dev Mac
/// (2026-10-14, six 8s windows) the wall clock advanced 107-109us LESS than the
/// monotonic clock per 8s (~13.5 ppm), so a park of exactly the cooldown could
/// wake while the wall clock still read the account as cooling, and the reprobe
/// re-detected the sweep after one hop instead of two. 50ms sits far above
/// that lag and above the NTP slew bound (500 ppm x 8s = 4ms), and is noise
/// against an 8s pace. A wall-clock STEP (manual set, NTP step) is not covered;
/// no finite margin could be.
const SWEEP_PARK_CLOCK_MARGIN: Duration = Duration::from_millis(50);

/// Length of one completed-sweep park: [`DEFAULT_HEURISTIC_COOLDOWN`] plus
/// [`SWEEP_PARK_CLOCK_MARGIN`], so the wall-clock cooldowns the sweep recorded
/// have expired when the monotonic sleep ends. Pure, so the invariant is
/// unit-testable without an 8-second sleep.
fn sweep_park_duration() -> Duration {
    DEFAULT_HEURISTIC_COOLDOWN + SWEEP_PARK_CLOCK_MARGIN
}

/// Classification of an upstream response/failure, driving the retry
/// decision table in the architecture doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamSignal {
    /// Success (or any status that should be relayed as-is).
    Relay,
    /// 429: park the account for `retry_after` (exact when present). Retry
    /// the same request on the next eligible account if parked > 5s, else
    /// wait it out on the same account.
    RateLimited { retry_after: Option<Duration> },
    /// 401 on an oauth account: force one refresh and retry; a second 401
    /// marks the account `AuthFailed` and switches.
    AuthRejected,
    /// 5xx / connect reset / timeout: transient — close the client
    /// connection (502 + `Connection: close`) and let the client retry.
    Transient,
    /// The provider refused the account itself (Claude SDK): mark it errored,
    /// switch, retry (bounded).
    Persistent,
}

/// Classify an upstream response status (+ headers, for `retry-after`).
pub fn classify(status: StatusCode, headers: &HeaderMap) -> UpstreamSignal {
    if status == StatusCode::TOO_MANY_REQUESTS {
        UpstreamSignal::RateLimited {
            retry_after: parse_retry_after(headers),
        }
    } else if status == StatusCode::UNAUTHORIZED {
        UpstreamSignal::AuthRejected
    } else if status.is_server_error() {
        UpstreamSignal::Transient
    } else {
        UpstreamSignal::Relay
    }
}

/// The Messages body with the `x-llmux-effort` header applied (#349), or
/// `None` when it does not apply: no header, an unknown value, a non-Messages
/// ingress (a native client sends its own effort; `body` is only its metadata
/// summary there), or an llmux-internal request — a title, status, quota or
/// helper turn (subagent, compaction, summary) keeps its own effort, so a
/// persistent session never turns them into 24-hour turns. Built at most once
/// per request, and only when a codex arm needs the body.
fn effort_header_body(
    headers: &HeaderMap,
    body: &Bytes,
    not_messages: bool,
    kind: &str,
) -> Option<Bytes> {
    if not_messages || !headers.contains_key(crate::provider::codex::EFFORT_HEADER) {
        return None;
    }
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    if super::internal_requests::task(&value, kind).is_some() {
        return None;
    }
    match crate::provider::codex::apply_effort_header(body, headers) {
        std::borrow::Cow::Owned(rewritten) => Some(Bytes::from(rewritten)),
        std::borrow::Cow::Borrowed(_) => None,
    }
}

/// Strip hop-by-hop headers, `accept-encoding` (avoid decompression
/// mismatch) and `content-length` (recomputed by reqwest from the buffered
/// body) from an outgoing request.
pub fn strip_hop_by_hop(headers: &mut HeaderMap) {
    headers.remove(super::internal_requests::LAUNCH_MODEL_HEADER);
    headers.remove(super::internal_requests::LAUNCH_TIME_HEADER);
    headers.remove(crate::catalog::CODEX_WINDOWS_HEADER);
    // llmux's own per-request effort (#349): read into the codex body, never
    // sent on to Anthropic or OpenRouter.
    headers.remove(crate::provider::codex::EFFORT_HEADER);
    for name in HOP_BY_HOP_HEADERS {
        headers.remove(name);
    }
    headers.remove(header::ACCEPT_ENCODING);
    headers.remove(header::CONTENT_LENGTH);
}

/// The free-tier rolling window cli-chat-proxy advertises ("Usage resets
/// over a rolling 24-hour window") — an ESTIMATE used as probe-not-before
/// when a grok 429 carries the exhaustion marker but no Retry-After
/// (CLIProxyAPI xai_executor.go:2521-2545; docs/grok/spec.md §R1).
pub(crate) const GROK_FREE_USAGE_COOLDOWN: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether a grok 429 error body names free-tier exhaustion. Substring match
/// on the detail text, mirroring CLIProxyAPI's `code`/`error` scan.
pub(crate) fn grok_free_usage_exhausted(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("free-usage-exhausted") || lower.contains("included free usage")
}

/// Probe-not-before ESTIMATE for a gemini 429 whose body says the quota is
/// exhausted but carries no retry delay (docs/gemini/spec.md §R6): the real
/// reset is the served model's `quotaInfo.resetTime`, unknown on this path.
pub(crate) const GEMINI_QUOTA_COOLDOWN: Duration = Duration::from_secs(60 * 60);

/// Operator message for a gemini account Google suspended (403 naming the
/// Terms of Service). Benched, never rotated as a transient error.
pub(crate) const GEMINI_TOS_MESSAGE: &str =
    "Google suspended Antigravity access for this account (ToS); appeal before re-enabling";

/// Local refusal for a Claude Code request routed to the gemini group.
/// Google's Antigravity backend refuses Claude Code requests (429
/// RESOURCE_EXHAUSTED on Claude Code bodies while the same account served
/// Codex, 2026-10-15), and every refused call is logged against the user's
/// Google account — so llmux answers locally and never forwards them.
pub(crate) const GEMINI_CLAUDE_CODE_REFUSAL: &str = "gemini models are not available from Claude Code: Google's Antigravity backend refuses Claude Code requests, so llmux does not forward them. Use gemini from Codex: llmux run --codex -- -m gemini";

/// Whether a request is Claude Code traffic routed to the gemini group — the
/// client policy gate behind [`GEMINI_CLAUDE_CODE_REFUSAL`]. Keyed on the
/// client identity only (a `claude-cli/` User-Agent: `claude-cli/<v>
/// (external, cli)` interactive, `(external, sdk-cli)` from the SDK), never
/// on prompt content — and never on the endpoint: Claude Code reaches the
/// gemini group on ANY method and path (`/v1/messages`, its `count_tokens`,
/// the Responses ingress), and none of it may.
fn refuses_claude_code_gemini(group: Option<BackendGroup>, headers: &HeaderMap) -> bool {
    group == Some(BackendGroup::Gemini) && claude_cli(headers)
}

fn claude_cli(headers: &HeaderMap) -> bool {
    headers
        .get(header::USER_AGENT)
        .and_then(|ua| ua.to_str().ok())
        .is_some_and(|ua| ua.starts_with("claude-cli/"))
}

/// Google RPC `details[]` entry types a gemini 429 carries.
const GOOGLE_RETRY_INFO: &str = "type.googleapis.com/google.rpc.RetryInfo";
const GOOGLE_ERROR_INFO: &str = "type.googleapis.com/google.rpc.ErrorInfo";

/// The wait a gemini 429 body asks for (docs/gemini/spec.md §R6, trace S7):
/// the stated delay when there is one ([`gemini_stated_delay`]), else
/// [`GEMINI_QUOTA_COOLDOWN`] when the body names quota exhaustion
/// (`ErrorInfo.reason = QUOTA_EXHAUSTED`), else `None` — a
/// `RATE_LIMIT_EXCEEDED` without a delay takes the ordinary
/// no-retry-after path. `body` is the RAW upstream error body: the condensed
/// activity detail drops `details[]`.
pub(crate) fn gemini_retry_after(body: &str) -> Option<Duration> {
    gemini_stated_delay(body)
        .or_else(|| gemini_quota_exhausted(body).then_some(GEMINI_QUOTA_COOLDOWN))
}

/// The delay a gemini 429 body STATES: `RetryInfo.retryDelay`, else
/// `ErrorInfo.metadata.quotaResetDelay` (CLIProxyAPI `ParseRetryDelay`),
/// rounded UP to whole seconds. Accepts the RPC object or a one-element
/// array of it.
fn gemini_stated_delay(body: &str) -> Option<Duration> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let error = value
        .get("error")
        .or_else(|| value.get(0).and_then(|first| first.get("error")))?;
    let details = error.get("details")?.as_array()?;
    let field = |kind: &str, pointer: &str| {
        details
            .iter()
            .filter(|detail| detail.get("@type").and_then(serde_json::Value::as_str) == Some(kind))
            .filter_map(|detail| detail.pointer(pointer).and_then(serde_json::Value::as_str))
            .find_map(parse_google_duration)
    };
    field(GOOGLE_RETRY_INFO, "/retryDelay")
        .or_else(|| field(GOOGLE_ERROR_INFO, "/metadata/quotaResetDelay"))
}

/// Whether a gemini 429 body names quota exhaustion: the `QUOTA_EXHAUSTED`
/// reason, or the same words in free text (CLIProxyAPI's keyword fallback).
fn gemini_quota_exhausted(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("quota_exhausted") || lower.contains("quota exhausted")
}

/// A Google duration (`"3.2s"`, protobuf JSON form) or Go-style compound
/// (`"1h2m3.5s"`, `"250ms"`) rounded UP to whole seconds. `None` for an
/// unparseable or zero duration — no usable wait.
fn parse_google_duration(text: &str) -> Option<Duration> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    let mut nanos: f64 = 0.0;
    while !rest.is_empty() {
        let number_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number: f64 = rest[..number_len].parse().ok()?;
        rest = &rest[number_len..];
        let unit_len = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let scale = match &rest[..unit_len] {
            "h" => 3_600e9,
            "m" => 60e9,
            "s" => 1e9,
            "ms" => 1e6,
            "us" | "µs" => 1e3,
            "ns" => 1.0,
            _ => return None,
        };
        rest = &rest[unit_len..];
        nanos += number * scale;
    }
    if !nanos.is_finite() || nanos <= 0.0 {
        return None;
    }
    let secs = (nanos / 1e9).ceil();
    // Saturate absurd values instead of overflowing the cast.
    Some(Duration::from_secs(if secs >= u64::MAX as f64 {
        u64::MAX
    } else {
        secs as u64
    }))
}

/// Whether a gemini 403 body names a Terms-of-Service suspension.
fn gemini_tos_suspended(body: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    ["terms of service", "tos_violation", "suspended"]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Parse a `retry-after` header (delta-seconds form). The HTTP-date form is
/// not parsed — Anthropic sends seconds; an unparseable value falls back to
/// the heuristic cooldown via `None`.
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    let secs: u64 = value.parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// Per-request context threaded through the retry loop: the buffered
/// original request (headers/body are reused on every retry) plus the
/// request-log accumulator and the activity-event correlation handle.
struct ForwardContext {
    endpoint_origin: crate::tui::Endpoint,
    /// The client's own body on a non-Messages ingress
    /// ([`ingress::NativeInput`]); `None` on Messages. When set, `body` is
    /// only the metadata summary [`ingress::decode`] derived from it.
    native: Option<ingress::NativeInput>,
    ingress_body: Bytes,
    /// The account and upstream leg of a native-ingress exchange, for the
    /// raw-io capture [`ingress::adapt`] takes at the client boundary.
    native_account: Option<String>,
    native_upstream: Option<crate::proxy::raw_io::UpstreamRaw>,
    method: Method,
    path_query: String,
    headers: HeaderMap,
    body: Bytes,
    /// `body` with `output_config.effort` set from the `x-llmux-effort`
    /// header ([`effort_header_body`]), built the first time a codex arm asks
    /// ([`Self::codex_body`]) — a request routed elsewhere never pays for it;
    /// `None` inside when the header does not apply.
    codex_effort_body: std::sync::OnceLock<Option<Bytes>>,
    request_id: u64,
    log_enabled: bool,
    sections: Vec<String>,
    /// Correlates RequestStarted → Routed → Finished in the activity feed.
    activity_id: u64,
    started: std::time::Instant,
    /// The instant the SERVED upstream attempt was dispatched (set when its
    /// upload starts, [`crate::proxy::uplink`]; retries overwrite it, so the value the
    /// relay sees belongs to the attempt that actually produced the
    /// response). TTFB/TTFT are measured from THIS baseline — measuring from
    /// `started` would fold body buffering, scheduling, the wait for a turn to
    /// upload, token refreshes, and 429 parks into a provider metric. `None`
    /// means no attempt was sent, including local token estimates. Never clear
    /// it between retries.
    dispatched: Option<std::time::Instant>,
    /// The model named in the request body (for the routing log line).
    model: Option<String>,
    /// The keyless per-client metering identity (`metadata.user_id`) parsed
    /// from the request body once at entry (issue #32). `None` → the request is
    /// attributed to the `unknown` bucket. The classifier adapter separately
    /// normalizes the identity to scope its main-model context.
    user_id: Option<String>,
    codex_session_id: Option<String>,
    /// KEYED tenant attribution id resolved by the auth gate (multi-tenant
    /// #22): client-key id / `legacy` / `local`. Counting only; the gate
    /// already enforced access before forward ran.
    tenant: Option<String>,
    /// Message-kind classification + input excerpt (TUI UI-3 U1), decided once
    /// at entry from the buffered body by [`crate::proxy::classify`]. Display
    /// classification; auto-mode routing uses a stricter monitor signature.
    kind: Option<String>,
    excerpt: Option<String>,
    /// The backend group this request routes to, OR `None` when routing is
    /// disabled (the legacy single-slot / cross-group-overflow path). When
    /// `Some`, the scheduler is filtered to that group and the leased
    /// credential must belong to it.
    group: Option<BackendGroup>,
    /// The backend group that actually SERVED the request, set once the
    /// account is leased and the provider path is chosen (`None` before
    /// then, e.g. a pre-routing failure). Drives the activity log's
    /// group/model/effort columns even when `group` is `None` (routing off).
    served_by: Option<BackendGroup>,
    /// The pool of the lane the current lease was served from (`.prd/28`
    /// trace T1 3d), set at every lease. Activity and raw-io records name it
    /// whenever they name the serving account.
    served_pool: Option<PoolId>,
    /// Whether the anthropic provider floats a superseded claude id in this
    /// body to its family alias's owner
    /// ([`crate::provider::anthropic::floats_superseded_ids`], evaluated once
    /// at entry on the same bytes the provider receives). `false` on the
    /// Responses ingress, whose Agent SDK path resolves aliases only. Read by
    /// [`recorded_claude_model`] so activity names the model that served.
    superseded_float: bool,
    /// What the Responses compatibility gate found in this request, computed
    /// ONCE (pre-refresh) and replayed onto whichever terminal leg answers —
    /// the streamed SSE response and the aggregated JSON one must report the
    /// same losses. `None` on every non-Responses path: anthropic/openrouter
    /// requests go upstream verbatim and have nothing to report.
    compatibility: Option<responses_request::CompatibilityReport>,
    auto_classifier: Option<super::auto_classifier::Route>,
    /// `(client model stamp, sessionId)` of the Messages body the gemini
    /// request was built from, set at dispatch. The relay's converter must
    /// cache streamed thought signatures under the SAME session id the next
    /// turn's `build_request` derives — on the Responses ingress `body` is
    /// only the metadata summary (last user text), not that Messages body.
    gemini_converter: Option<(String, String)>,
    /// The private reasoning this request sends back, when its model can read
    /// it only on the account that produced it (issue #392). Set once the
    /// serving group is known ([`Self::reasoning_sent_back`]).
    reasoning: Option<affinity::SentBack>,
}

impl ForwardContext {
    /// The Messages body the codex provider translates and Activity reads:
    /// the client's body with the `x-llmux-effort` header applied when it
    /// applies ([`effort_header_body`]), else the body itself. Only the codex
    /// arms read it — the header never changes what an anthropic, grok, gemini
    /// or openrouter backend gets.
    fn codex_body(&self) -> &[u8] {
        self.codex_effort_body
            .get_or_init(|| {
                let messages = self.path_query.split('?').next() == Some("/v1/messages");
                effort_header_body(
                    &self.headers,
                    &self.body,
                    self.native.is_some() || !messages,
                    self.kind.as_deref().unwrap_or(""),
                )
            })
            .as_deref()
            .unwrap_or(&self.body)
    }

    /// `None` when nothing ties the request to an account. The Responses and
    /// Gemini ingresses never return Claude's signed blocks, and the Gemini
    /// one no Codex reasoning either.
    fn reasoning_sent_back(&self, group: Option<BackendGroup>) -> Option<affinity::SentBack> {
        match (group, &self.native) {
            (Some(BackendGroup::Codex), None) => {
                let body = serde_json::from_slice(&self.body).unwrap_or_default();
                Some(affinity::SentBack::to_codex(&body))
            }
            (Some(BackendGroup::Codex), Some(_)) => {
                self.responses_input().map(affinity::SentBack::to_codex)
            }
            (_, None) => affinity::SentBack::to_claude(self.model.as_deref()?, &self.body),
            _ => None,
        }
    }

    /// Notes which account produced each block of reasoning in an answer,
    /// before the client has it, so the request that sends it back finds it.
    fn note_reasoning(
        &self,
        state: &AppState,
        account: &AccountId,
    ) -> impl FnMut(&str) + Send + 'static {
        let mut answer = self.reasoning.as_ref().map(affinity::Answer::to);
        let (reasoning, account) = (Arc::clone(&state.reasoning), account.clone());
        let id = self.activity_id;
        move |event| {
            let Some(answer) = answer.as_mut() else {
                return;
            };
            if event.contains("input_transformations") {
                let ended = super::sse::event_json(event).unwrap_or_default();
                log_left_out(id, &account, &ended["response"]);
            }
            let produced = answer.on_event(event);
            if !produced.is_empty() {
                reasoning
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .note(produced, &account);
            }
        }
    }

    /// The Responses request body, on the Responses ingress only.
    fn responses_input(&self) -> Option<&serde_json::Value> {
        self.native
            .as_ref()
            .and_then(ingress::NativeInput::responses)
    }

    fn codex_meta(&self, state: &AppState) -> (String, Option<String>, bool) {
        self.auto_classifier
            .as_ref()
            .filter(|r| r.group() == BackendGroup::Codex)
            .map(|r| r.meta())
            .unwrap_or_else(|| state.codex.request_meta(self.codex_body()))
    }

    fn grok_meta(&self, state: &AppState) -> (String, Option<String>) {
        self.auto_classifier
            .as_ref()
            .filter(|r| r.group() == BackendGroup::Grok)
            .map(|r| {
                let (model, effort, _) = r.meta();
                (model, effort)
            })
            .unwrap_or_else(|| state.grok.request_meta(&self.body))
    }

    fn translated_body(&self) -> &[u8] {
        self.auto_classifier
            .as_ref()
            .map(|r| r.body.as_ref())
            .unwrap_or(&self.body)
    }

    fn log(&mut self, section: String) {
        if self.log_enabled {
            self.sections.push(section);
        }
    }

    fn flush_log(&mut self, state: &AppState) {
        if let Some(logger) = &state.logger {
            if self.log_enabled {
                logger.write(self.request_id, std::mem::take(&mut self.sections));
            }
        }
    }

    /// A harness override is known even before a lease. Otherwise use the
    /// backend that served the request, not the originally selected group.
    fn finished_meta(&self, state: &AppState) -> FinishedMeta {
        let override_group = self.auto_classifier.as_ref().map(|r| r.group());
        match override_group.or(self.served_by) {
            Some(served) => self.routed_meta(state, served),
            // An early failure classified to the claude group would have been
            // served through the same resolver, so it names the same model;
            // any other (or no) group keeps the inbound string.
            None => FinishedMeta {
                group: self.group.map(|g| g.as_str().to_string()),
                model: if self.group == Some(BackendGroup::Claude) {
                    recorded_claude_model(self.model.as_deref(), self.superseded_float)
                } else {
                    self.model.clone()
                },
                effort: claude_effort(&self.body),
                fast: false,
            },
        }
    }

    /// Served (group, model, effort, fast) for in-flight attribution (req11),
    /// for the group of the leased credential: codex → the PER-REQUEST
    /// resolved upstream model + effective effort/fast; claude → the inbound
    /// model (a floated superseded id recorded as the served id, see
    /// [`recorded_claude_model`]) + client effort, never fast. Also used at finish.
    fn routed_meta(&self, state: &AppState, served: BackendGroup) -> FinishedMeta {
        let (group, model, effort, fast) = match served {
            BackendGroup::Codex => {
                let (model, effort, fast) = self.codex_meta(state);
                (Some("codex".to_string()), Some(model), effort, fast)
            }
            BackendGroup::Grok => {
                let (model, effort) = self.grok_meta(state);
                (Some("grok".to_string()), Some(model), effort, false)
            }
            BackendGroup::OpenRouter => (
                Some("openrouter".to_string()),
                // The provider normalizes advertised pins to billable wire slugs.
                Some(crate::provider::openrouter::resolve_model(
                    self.model.as_deref(),
                    state.openrouter.model(),
                )),
                claude_effort(&self.body),
                false,
            ),
            BackendGroup::Claude => (
                Some("claude".to_string()),
                recorded_claude_model(self.model.as_deref(), self.superseded_float),
                claude_effort(&self.body),
                false,
            ),
            // Gemini encodes the thinking level in its resolved model id.
            BackendGroup::Gemini => (
                Some("gemini".to_string()),
                Some(state.gemini.request_meta(&self.body).0),
                None,
                false,
            ),
        };
        FinishedMeta {
            group,
            model,
            effort,
            fast,
        }
    }

    /// The raw-io capture target for this request, or `None` when capture is
    /// disabled (`config.raw_io.enabled == false`) or no state dir resolved
    /// (`state.raw_io_path == None`). When `None`, [`Self::capture_raw_io`] is a no-op
    /// and no record is built — so capture is genuinely off the hot path.
    fn raw_io_path<'a>(&self, state: &'a AppState) -> Option<&'a std::path::Path> {
        // A native ingress captures both sides at the client boundary, after
        // the return transform (`ingress::adapt`).
        if self.native.is_some() {
            return None;
        }
        if state
            .settings_live
            .raw_io_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            state.raw_io_path.as_deref()
        } else {
            None
        }
    }

    /// Only the validated selection and exact Messages opt-in outlive dispatch.
    /// Never keep the launcher's picker table or raw request headers for metering.
    fn activity(&self, state: &AppState, account: Option<&AccountId>) -> RequestActivity {
        let meta = self.finished_meta(state);
        let context_model = self.context_model(meta.model.as_deref());
        let codex_context_window =
            self.picker_window(meta.model.as_deref(), context_model.as_deref());
        let claude_1m = self.served_by == Some(BackendGroup::Claude)
            && self.native.is_none()
            && self.method == Method::POST
            && self.path_query.split('?').next() == Some("/v1/messages")
            && self.headers.get_all("anthropic-beta").iter().any(|v| {
                v.to_str().is_ok_and(|s| {
                    s.split(',')
                        .any(|beta| beta.trim() == "context-1m-2025-08-07")
                })
            });
        RequestActivity {
            events: state.events.clone(),
            delivery: None,
            activity_id: self.activity_id,
            method: self.method.to_string(),
            path: self.path_query.clone(),
            endpoint_origin: self.endpoint_origin,
            account: account.map(|a| a.0.clone()),
            pool: self.pool_of(account),
            started: self.started,
            dispatched: self.dispatched.unwrap_or(self.started),
            meta,
            user_id: self.user_id.clone(),
            codex_session_id: self.codex_session_id.clone(),
            tenant: self.tenant.clone(),
            context_model,
            codex_context_window,
            claude_1m,
            kind: self.kind.clone(),
            excerpt: self.excerpt.clone(),
        }
    }

    /// Take the log sections but leave the request intact for `ingress::adapt`.
    fn take_relay_capture(&mut self, state: &AppState, account: &AccountId) -> RelayCapture {
        let raw_io_path = self.raw_io_path(state).map(std::path::Path::to_path_buf);
        RelayCapture {
            totals: state.totals.clone(),
            logger: state.logger.clone(),
            request_id: self.request_id,
            sections: std::mem::take(&mut self.sections),
            log_enabled: self.log_enabled,
            activity: self.activity(state, Some(account)),
            raw_io_request: raw_io_path
                .as_ref()
                .map(|_| self.ingress_body.clone())
                .unwrap_or_default(),
            raw_io_req_headers: raw_io_path
                .as_ref()
                .map(|_| redacted_header_pairs(&self.headers)),
            raw_io_path,
        }
    }

    /// Best-effort raw payload capture (Feature B) for the NON-streaming /
    /// buffered terminal points (codex aggregate, codex error, the JSON relay
    /// path). Streaming relays use `RelayCapture` and the teed bytes in their
    /// `finish` closures instead.
    /// `response` is the body delivered to the client (or the error body).
    /// `upstream` is the proxy→API half of a TRANSLATED exchange (`None` on
    /// the byte-identity passthrough — the 2-payload case). A `None` path
    /// makes this a complete no-op.
    fn capture_raw_io(
        &self,
        state: &AppState,
        account: Option<&AccountId>,
        status: StatusCode,
        response: &[u8],
        response_headers: Option<&HeaderMap>,
        upstream: Option<crate::proxy::raw_io::UpstreamRaw>,
    ) {
        let Some(path) = self.raw_io_path(state) else {
            return;
        };
        let FinishedMeta { group, model, .. } = self.finished_meta(state);
        crate::proxy::raw_io::capture(
            Some(path),
            self.activity_id,
            group,
            model,
            account.map(|a| a.0.clone()),
            self.pool_of(account),
            Some(status.as_u16()),
            Some(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)),
            &self.ingress_body,
            response,
            state.config.raw_io.max_body_bytes,
            Some(redacted_header_pairs(&self.headers)),
            response_headers.map(redacted_header_pairs),
            upstream,
        );
    }

    /// The request as the client sent it.
    fn as_sent(&self) -> ProviderRequest {
        ProviderRequest {
            method: self.method.clone(),
            path: self.path_query.clone(),
            headers: self.headers.clone(),
            body: self.body.clone(),
        }
    }

    /// Who goes first when the line to the upstream is full.
    fn priority(&self) -> Priority {
        if self
            .auto_classifier
            .as_ref()
            .is_some_and(|r| r.is_monitor())
        {
            return Priority::Now;
        }
        match self.kind.as_deref() {
            // A tool call waits for this one, with a deadline of its own.
            Some("security") => Priority::Now,
            Some(
                "subagent" | "progress" | "suggest" | "recap" | "summary" | "audit" | "status"
                | "title",
            ) => Priority::Later,
            _ => Priority::First,
        }
    }

    /// No response body or usage is not proof of a free request. Once any
    /// dispatch was attempted, even a local retry exit may hide upstream work.
    fn unmetered_class(&self) -> crate::pricing::PriceClass {
        if self.dispatched.is_none() {
            crate::pricing::PriceClass::NON_INFERENCE
        } else {
            crate::pricing::PriceClass::STANDARD
        }
    }

    /// No pump timing for a buffered upstream body or an early exit. An
    /// unmeasured dispatch is not proof of a free request.
    fn emit_finished(
        &self,
        state: &AppState,
        account: Option<&AccountId>,
        status: StatusCode,
        usage: Option<sse::StreamUsage>,
    ) {
        let (usage, class) = match usage {
            Some(mut usage) => {
                usage.mark_sub_speeds(&sse::RequestedSpeed::from_body(&self.body));
                let class = served_class(usage.unbilled_refusal, usage.us_inference);
                (usage, class)
            }
            None => (sse::StreamUsage::default(), self.unmetered_class()),
        };
        self.activity(state, account).finish(
            status,
            usage,
            class,
            sse::StreamTiming::default(),
            false,
        );
    }

    /// Keep the picker row separate from the served model used for billing.
    /// Never transfer a suffix from an unrecognized request to the fallback pin.
    fn context_model(&self, served: Option<&str>) -> Option<String> {
        let served = served?;
        match self.served_by? {
            BackendGroup::OpenRouter => crate::catalog::OPENROUTER_MODELS
                .iter()
                .find(|(_, slug, ..)| *slug == served)
                .map(|(id, ..)| id.to_string()),
            BackendGroup::Codex => {
                // Codex alias ownership is static. A bare alias can belong to
                // the twin (astra), or explicitly opt in (sol[1m]).
                let requested = self.model.as_deref()?.trim().to_ascii_lowercase();
                let bare = requested.strip_suffix("[1m]").unwrap_or(&requested);
                let twin = CONTEXT_ROWS
                    .iter()
                    .find(|r| r.group == "codex" && r.id.strip_suffix("[1m]") == Some(served))?;
                let alias = |r: &crate::catalog::ModelEntry| r.aliases.iter().any(|a| a == bare);
                let selected = alias(twin)
                    || (bare != requested
                        && (bare == served
                            || CONTEXT_ROWS.iter().any(|r| r.id == served && alias(r))));
                selected.then(|| twin.id.to_string())
            }
            _ => None,
        }
    }

    /// A per-launch picker table is advisory, never used for routing or billing.
    /// Match the actual submitted id (or its catalog alias) AND the served row:
    /// a request silently routed to the configured pin did not select that row.
    fn picker_window(&self, served: Option<&str>, context_model: Option<&str>) -> Option<u64> {
        self.responses_input()?;
        let group = self.served_by?;
        let table = picker_table(&self.headers)?;
        let served = served?;
        let requested = self.model.as_deref()?.trim().to_ascii_lowercase();
        // context_model already proved that a Codex twin (including a
        // suffixed alias) resolves to this served model. For base rows, still
        // require an exact id or alias so the pin cannot inherit a hint.
        let id = match group {
            BackendGroup::Claude => crate::catalog::resolve_claude_alias(served).unwrap_or(served),
            _ => context_model.unwrap_or(served),
        };
        let row = CONTEXT_ROWS
            .iter()
            .find(|r| r.group == group.as_str() && r.id.eq_ignore_ascii_case(id))?;
        let selected = match group {
            BackendGroup::Codex if context_model.is_some() => true,
            BackendGroup::Grok => {
                requested.strip_suffix("[1m]").unwrap_or(&requested) == served
                    || matches!(requested.as_str(), "grok" | "grok[1m]")
            }
            BackendGroup::OpenRouter => requested == row.id || requested == "or",
            _ => requested == row.id || row.aliases.contains(&requested),
        };
        if !selected {
            return None;
        }
        let id = row.id.as_ref();
        let mut matches = table
            .split(',')
            .filter_map(|entry| entry.split_once('='))
            .filter(|(key, _)| *key == id);
        let value = matches.next()?.1;
        if matches.next().is_some() {
            return None;
        }
        // Distinguish an unresolved explicit picker override from raw API
        // traffic (no hint). The former must not display a guessed window.
        if value == "?" {
            return Some(0);
        }
        let size = value.parse::<u64>().ok()?;
        let ceiling = if group == BackendGroup::Codex {
            crate::catalog::codex_picker_ceiling(id, row.max_context)?
        } else {
            row.max_context?
        };
        (size > 0 && size <= ceiling).then_some(size)
    }

    /// The pool a record names next to `account`: the served lane's, and
    /// only while the record names a serving account (a pre-routing or
    /// walk-exhausted finish names neither).
    fn pool_of(&self, account: Option<&AccountId>) -> Option<String> {
        account
            .and(self.served_pool.as_ref())
            .map(|pool| pool.0.clone())
    }

    /// [`refuses_claude_code_gemini`] for this request, served by `group`.
    fn is_claude_code_gemini(&self, group: Option<BackendGroup>) -> bool {
        refuses_claude_code_gemini(group, &self.headers)
    }

    /// The local answer to a Claude Code request that would be served by the
    /// gemini group — the ONE place the refusal is logged, emitted and shaped,
    /// shared by the early gate (no lease) and the post-lease backstop
    /// (`account` = the leased gemini account). A 400 `invalid_request_error`
    /// because Claude Code retries 429/5xx but not 400: one prompt is one
    /// local refusal and zero Antigravity calls. Shaped for the ingress the
    /// client spoke (the Responses error envelope on `/v1/responses`, the
    /// Messages one otherwise) with the same text. The finished row names the
    /// requested model under group `gemini`.
    fn claude_code_gemini_refusal(
        &mut self,
        state: &AppState,
        account: Option<&AccountId>,
    ) -> Response {
        let requested = self.model.as_deref().unwrap_or("gemini");
        let message = format!("{requested}: {GEMINI_CLAUDE_CODE_REFUSAL}");
        self.log(format!("=== ERROR ===\n{message}"));
        self.flush_log(state);
        state.emit(ActivityEvent::Error {
            context: Some("gemini".into()),
            message: message.clone(),
        });
        state.emit(ActivityEvent::RequestFinished {
            id: self.activity_id,
            endpoint: self.endpoint_origin,
            method: self.method.to_string(),
            path: self.path_query.clone(),
            account: account.map(|a| a.0.clone()),
            pool: self.pool_of(account),
            status: StatusCode::BAD_REQUEST.as_u16(),
            context_model: None,
            codex_context_window: None,
            codex_session_id: self.codex_session_id.clone(),
            duration: self.started.elapsed(),
            tokens: None,
            group: Some(BackendGroup::Gemini.as_str().to_string()),
            model: self.model.clone(),
            effort: None,
            fast: Some(false),
            ttfb_ms: None,
            ttft_ms: None,
            gen_ms: None,
            aborted: false,
            user_id: self.user_id.clone(),
            kind: self.kind.clone(),
            excerpt: self.excerpt.clone(),
            tenant: self.tenant.clone(),
            sub_usage: Vec::new(),
            price_class: self.unmetered_class(),
        });
        ingress::error(self.endpoint_origin, StatusCode::BAD_REQUEST, &message)
    }
}

/// The backend group / served model / per-request effort / fast flag attributed
/// to a finished request, for the activity event and raw-io capture. Codex
/// carries the effective per-request effort and fast; Claude the thinking
/// budget and `fast = false`.
struct FinishedMeta {
    group: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    fast: bool,
}

/// Request state owned by the `'static` SSE finish callback. The response
/// headers, converter and lease stay with the relay that handles the stream.
///
/// Raw I/O keeps the original client input only when capture is enabled.
/// Both relays tee the client bytes AFTER forwarding them (unchanged on
/// passthrough, emitted SSE on translation). The debug excerpt (`captured`,
/// 8 KiB `BODY_LOG_LIMIT`) and raw payload (`raw_captured`, `max_body_bytes`)
/// are observe-only and capped independently.
struct RelayCapture {
    totals: std::sync::Arc<super::server::UsageTotals>,
    logger: Option<std::sync::Arc<super::logging::RequestLogger>>,
    request_id: u64,
    sections: Vec<String>,
    log_enabled: bool,
    activity: RequestActivity,
    raw_io_path: Option<std::path::PathBuf>,
    raw_io_request: Bytes,
    raw_io_req_headers: super::raw_io::HeaderPairs,
}

/// A Messages relay can finish before the return adapter validates its last
/// block. The two tasks each hold one handle. The last one to exit publishes
/// the single measured event, without keeping the account lease alive.
#[derive(Clone, Default)]
pub(super) struct ReturnActivity(std::sync::Arc<ReturnOutcome>);

#[derive(Default)]
struct ReturnOutcome {
    measured: std::sync::OnceLock<(tokio::sync::mpsc::Sender<ActivityEvent>, ActivityEvent)>,
    failure: std::sync::OnceLock<StatusCode>,
}

impl ReturnActivity {
    pub(super) fn failed(&self, status: StatusCode) {
        let _ = self.0.failure.set(status);
    }
}

impl Drop for ReturnOutcome {
    fn drop(&mut self) {
        let Some((events, mut event)) = self.measured.take() else {
            return;
        };
        if let (
            Some(code),
            ActivityEvent::RequestFinished {
                status, aborted, ..
            },
        ) = (self.failure.get(), &mut event)
        {
            *status = code.as_u16();
            *aborted = true;
        }
        let _ = events.try_send(event);
    }
}

/// Shared by buffered, passthrough and translated completions. A streamed
/// provider can change the serving model after the request has been routed.
struct RequestActivity {
    events: Option<tokio::sync::mpsc::Sender<ActivityEvent>>,
    delivery: Option<ReturnActivity>,
    activity_id: u64,
    method: String,
    path: String,
    endpoint_origin: crate::tui::Endpoint,
    started: std::time::Instant,
    dispatched: std::time::Instant,
    account: Option<String>,
    pool: Option<String>,
    meta: FinishedMeta,
    user_id: Option<String>,
    codex_session_id: Option<String>,
    tenant: Option<String>,
    claude_1m: bool,
    context_model: Option<String>,
    codex_context_window: Option<u64>,
    kind: Option<String>,
    excerpt: Option<String>,
}

impl RequestActivity {
    fn finish(
        self,
        status: StatusCode,
        usage: sse::StreamUsage,
        price_class: crate::pricing::PriceClass,
        timing: sse::StreamTiming,
        aborted: bool,
    ) {
        let Some(events) = self.events else { return };
        let tokens = reported_tokens(&usage);
        let FinishedMeta {
            group,
            model,
            effort,
            fast,
        } = self.meta;
        // Build and Build Fast share the 4.7 context row, not necessarily its price.
        let same_window = usage.served_model.as_deref().is_none_or(|reported| {
            model.as_deref() == Some(reported)
                || (group.as_deref() == Some("grok")
                    && model.as_deref() == Some("grok-4.7")
                    && matches!(reported, "grok-4.7-build" | "grok-4.7-build-fast"))
        });
        let model = usage.served_model.or(model);
        let context_model = if self.claude_1m {
            model.as_deref().and_then(|served| {
                crate::catalog::CLAUDE_MODELS.iter().find_map(|(id, ..)| {
                    id.strip_suffix("[1m]")
                        .filter(|base| base.eq_ignore_ascii_case(served.trim()))
                        .map(|_| id.to_string())
                })
            })
        } else {
            self.context_model.filter(|_| same_window)
        };
        let finished = ActivityEvent::RequestFinished {
            id: self.activity_id,
            endpoint: self.endpoint_origin,
            codex_context_window: self.codex_context_window.filter(|_| same_window),
            codex_session_id: self.codex_session_id,
            context_model,
            method: self.method,
            path: self.path,
            account: self.account,
            pool: self.pool,
            status: status.as_u16(),
            duration: self.started.elapsed(),
            tokens,
            group,
            model,
            effort,
            fast: Some(usage.served_fast.unwrap_or(fast)),
            ttfb_ms: timing.first_byte.map(|at| ms_since(self.dispatched, at)),
            ttft_ms: timing.first_content.map(|at| ms_since(self.dispatched, at)),
            // Measured inside the pump, before raw capture or JSON assembly.
            gen_ms: timing.gen_ms(),
            aborted,
            user_id: self.user_id,
            kind: self.kind,
            excerpt: self.excerpt,
            tenant: self.tenant,
            sub_usage: usage.sub_usage,
            price_class,
        };
        if let Some(delivery) = self.delivery {
            let _ = delivery.0.measured.set((events, finished));
        } else {
            let _ = events.try_send(finished);
        }
    }
}

/// The model a CLAUDE activity record names: the inbound string exactly as
/// sent (an alias stays `opus` — accounting resolves aliases itself), EXCEPT a
/// superseded id ([`crate::catalog::SUPERSEDED_CLAUDE_IDS`], e.g.
/// `claude-haiku-4-5-20251001`) on a request the anthropic provider floats
/// (`superseded_float`, [`ForwardContext::superseded_float`]): that one is
/// recorded as the id that actually served it, suffix-stripped
/// (`claude-haiku-5-5`). A superseded id that does not float (bare or
/// custom-system body, Responses ingress) reached Haiku 4.5 and is recorded
/// as sent.
///
/// Why: accounting (`tui::activity::normalize_model`, used by pricing, key
/// usage and the dashboard at read/replay time) deliberately does NOT float
/// superseded ids, so persisted records from before the 2026-10-23 float keep
/// their true Haiku 4.5 identity and price. A record written from the float
/// onward must therefore name the model that served it when it is written.
fn recorded_claude_model(model: Option<&str>, superseded_float: bool) -> Option<String> {
    let model = model?;
    let served = if superseded_float {
        crate::catalog::resolve_superseded_claude_id(model)
    } else {
        None
    };
    Some(match served {
        Some(served) => served.strip_suffix("[1m]").unwrap_or(served).to_string(),
        None => model.to_string(),
    })
}

/// Shape the Messages translation of a Codex (Responses) or agy (Gemini API)
/// request before the Claude Agent SDK bridge (`bridge/claude-agent.mjs`)
/// sends it to Claude:
///
/// - a curated alias resolves to its catalog id (aliases only: an explicit
///   Haiku 4.5 id from these frontends stays 4.5, since its record cannot
///   cheaply know a float; `-m haiku` already reaches Haiku 5.5);
/// - the efforts Claude lacks map onto its menu: `minimal` → `low`, `ultra`
///   → `max`, and `none` turns thinking off (`thinking: {type: "disabled"}`,
///   no effort);
/// - on a model that cannot turn thinking off
///   ([`crate::catalog::claude_thinking_always_on`]: Sonnet 5.6 and Opus
///   5.6, which answer 400 to it), `none` becomes adaptive thinking at `low`
///   effort instead — the replacement Anthropic's migration guide gives —
///   and the body carries `_llmux_thinking_always_on: true`, so the bridge's
///   own thinking-off default (a body with no effort) does the same. An
///   explicit `thinking: {type: "disabled"}` or `{type: "between_tools"}`
///   becomes adaptive too, at `low` unless the body names another effort
///   ([`crate::provider::anthropic::keep_thinking_on`], shared with the
///   native path).
///
/// The hint is reserved: a copy already in the body is removed first, so only
/// the resolved model decides it.
fn shape_claude_sdk_body(body: &mut serde_json::Value) {
    if let Some(fields) = body.as_object_mut() {
        fields.remove(THINKING_ALWAYS_ON_HINT);
    }
    if let Some(model) = body["model"].as_str() {
        let resolved = crate::catalog::resolve_claude_alias(model).unwrap_or(model);
        body["model"] = serde_json::json!(resolved);
    }
    let thinking_always_on = body["model"]
        .as_str()
        .is_some_and(crate::catalog::claude_thinking_always_on);
    match body
        .pointer("/output_config/effort")
        .and_then(serde_json::Value::as_str)
    {
        Some("none") if thinking_always_on => {
            body["output_config"] = serde_json::json!({"effort": "low"});
            body["thinking"] = serde_json::json!({"type": "adaptive"});
        }
        Some("none") => {
            body["output_config"] = serde_json::json!({});
            body["thinking"] = serde_json::json!({"type": "disabled"});
        }
        Some("minimal") => body["output_config"]["effort"] = serde_json::json!("low"),
        Some("ultra") => body["output_config"]["effort"] = serde_json::json!("max"),
        _ => {}
    }
    if thinking_always_on {
        crate::provider::anthropic::keep_thinking_on(body);
        body[THINKING_ALWAYS_ON_HINT] = serde_json::json!(true);
    }
}

/// The private body field that tells the Agent SDK bridge the model cannot
/// turn thinking off (`bridge/claude-agent.mjs`).
const THINKING_ALWAYS_ON_HINT: &str = "_llmux_thinking_always_on";

/// The per-request effort recorded for a CLAUDE request: the raw
/// `output_config.effort` string the client sent (Claude Code sends
/// low/medium/high/xhigh/max on the wire), when present; otherwise the
/// extended-thinking budget label ([`effort_from_thinking`]). `None` when
/// neither is present. Codex effort comes from the codex resolution instead.
fn claude_effort(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return None,
    };
    let output_config = value
        .get("output_config")
        .and_then(|c| c.get("effort"))
        .and_then(|e| e.as_str())
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_string);
    output_config.or_else(|| effort_from_thinking(body))
}

/// Map the inbound Anthropic `thinking` block to a compact effort label for
/// the activity log: `{budget/1000}k` when extended thinking is enabled, else
/// `None`. (For codex the effort comes from the per-request resolution, not the
/// body's thinking block.)
fn effort_from_thinking(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let thinking = v.get("thinking")?;
    if thinking.get("type").and_then(|t| t.as_str()) != Some("enabled") {
        return None;
    }
    match thinking.get("budget_tokens").and_then(|b| b.as_u64()) {
        Some(b) => Some(format!("{}k", (b / 1000).max(1))),
        None => Some("on".to_string()),
    }
}

fn format_headers(headers: &HeaderMap) -> String {
    headers
        .iter()
        .map(|(name, value)| format!("  {name}: {}", value.to_str().unwrap_or("<binary>")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Substrings that mark a header NAME as credential-shaped: its VALUE is
/// redacted before raw-io capture. The name stays visible — the raw viewer
/// still shows the header was sent, CDT-style — but the secret never lands
/// on disk.
const REDACTED_NAME_MARKS: [&str; 5] = ["auth", "key", "token", "secret", "cookie"];

/// Whether a header's value must be redacted from raw-io capture, by name
/// (lowercase per `HeaderName`). A substring heuristic instead of a fixed
/// name list (trinity review R2): the known llmux inbound surface is
/// `authorization` / `x-api-key` / cookies, but a future backend introducing
/// e.g. `x-goog-api-key` or `x-amz-security-token` must fail SAFE (redacted)
/// rather than silently persist to the append-only log until someone
/// remembers to extend a list.
fn header_is_sensitive(name: &str) -> bool {
    REDACTED_NAME_MARKS.iter().any(|mark| name.contains(mark))
}

/// Flatten a header map into `(name, value)` pairs in wire order for raw-io
/// capture, redacting credential values ([`header_is_sensitive`]) and
/// rendering non-UTF-8 values as a placeholder. Pure; never panics.
pub(crate) fn redacted_header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            let v = if header_is_sensitive(name.as_str()) {
                "•••redacted".to_string()
            } else {
                value.to_str().unwrap_or("<non-utf8>").to_string()
            };
            (name.as_str().to_string(), v)
        })
        .collect()
}

/// The proxy→API request half, captured at dispatch for raw-io's 4-payload
/// viewer (UI-8). Built ONLY on the translate path (codex/grok — the proxy
/// rewrites the payload there) and only while capture is enabled; the claude
/// passthrough forwards the client's bytes verbatim, so it stays `None` and
/// the raw viewer renders 2 payloads. Headers arrive pre-redacted; the `Bytes`
/// body clone is refcounted (cheap).
struct UpstreamMeta {
    url: String,
    headers: Vec<(String, String)>,
    body: bytes::Bytes,
}

impl UpstreamMeta {
    fn of(endpoint: &str, req: &ProviderRequest) -> Self {
        Self {
            url: format!("{}{}", endpoint.trim_end_matches('/'), req.path),
            headers: redacted_header_pairs(&req.headers),
            body: req.body.clone(),
        }
    }

    /// Join this request half with the upstream RESPONSE half observed at the
    /// terminal capture point. `response_body` must already be bounded
    /// (`raw_io::bounded_body` / `bounded_body_streamed`).
    fn into_raw(
        self,
        max_body_bytes: usize,
        response_body: Option<String>,
        response_headers: Option<Vec<(String, String)>>,
    ) -> crate::proxy::raw_io::UpstreamRaw {
        crate::proxy::raw_io::UpstreamRaw {
            url: Some(self.url),
            request_body: Some(crate::proxy::raw_io::bounded_body(
                &self.body,
                max_body_bytes,
            )),
            request_headers: Some(self.headers),
            response_body,
            response_headers,
        }
    }
}

fn body_excerpt(body: &[u8]) -> String {
    String::from_utf8_lossy(&body[..body.len().min(BODY_LOG_LIMIT)]).into_owned()
}

/// Read an upstream ERROR response body and condense it to a one-line detail
/// for the activity log. Consumes the response — only call it on paths that
/// would otherwise discard the body (429, 5xx). This is what lets the operator
/// tell a real per-account `rate_limit_error` apart from Anthropic's own
/// transient 429/5xx (`overloaded_error`, …), which the bare status hides.
async fn upstream_error_detail(response: reqwest::Response) -> String {
    match response.bytes().await {
        Ok(body) => condense_error_body(&body),
        Err(err) => format!("<error body unreadable: {}>", error_chain(&err)),
    }
}

/// Condense an error body to `type: message` (the Anthropic/codex error shape
/// `{"error":{"type","message"}}`) or a trimmed raw excerpt. Pure + testable.
fn condense_error_body(body: &[u8]) -> String {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(err) = v.get("error") {
            // xAI/grok error shape: `error` is a plain STRING (optionally
            // beside a `code`), e.g. `{"code":"subscription:free-usage-
            // exhausted","error":"You have exhausted…"}`. Preserve both —
            // the grok 429 marker match reads this condensed detail
            // (live receipt 2026-07-14: collapsing it to "error" made
            // free-usage-exhausted invisible and the 24h park unreachable).
            if let Some(msg) = err.as_str() {
                let code = v.get("code").and_then(|c| c.as_str()).unwrap_or("");
                return if code.is_empty() {
                    msg.to_string()
                } else {
                    format!("{code}: {msg}")
                };
            }
            let ty = err.get("type").and_then(|t| t.as_str()).unwrap_or("error");
            let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("");
            return if msg.is_empty() {
                ty.to_string()
            } else {
                format!("{ty}: {msg}")
            };
        }
    }
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "<empty body>".to_string()
    } else {
        trimmed.chars().take(300).collect()
    }
}

/// True if an [`axum::body::to_bytes`] error was caused by the body exceeding
/// the supplied length limit (vs. a genuine read/IO failure). axum wraps
/// `http_body_util::LengthLimitError` as the `source()` of the returned error
/// in that case (its documented detection contract); we walk the whole source
/// chain so a future extra wrapper layer doesn't silently turn a 413 into a
/// 400.
pub(crate) fn is_length_limit_error(err: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(cause) = source {
        if cause.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Anthropic-style JSON error response.
pub(super) fn error_response(status: StatusCode, error_type: &str, message: &str) -> Response {
    let body = serde_json::json!({
        "type": "error",
        "error": { "type": error_type, "message": message },
    });
    let mut response = Response::new(axum::body::Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

// ---------------------------------------------------------------------------
// Responses compatibility policy (codex/grok) — proxy side
// ---------------------------------------------------------------------------
//
// The translation rules live in `provider::responses_request`; this section
// owns the three things only the proxy can do: run the check BEFORE the
// credential refresh (so a request the backend cannot carry never spends a
// token grant or an upstream call), answer the refusals locally, and report
// what was lost on the response the client actually receives.

/// Request header choosing the compatibility MODE for a Responses backend.
const COMPATIBILITY_HEADER: &str = "x-llmux-compatibility";

/// Response header: the request fields that were NOT sent upstream.
const OMITTED_FIELDS_HEADER: &str = "x-llmux-omitted-fields";

/// Response header: every compatibility issue — the omissions above plus the
/// semantic ones (e.g. `max_tokens_semantics`, where the field IS sent but
/// its budget meaning is unproven).
const COMPATIBILITY_WARNINGS_HEADER: &str = "x-llmux-compatibility-warnings";

/// Response header marking a `count_tokens` answer as a local ESTIMATE rather
/// than a tokenizer's count. Its value is the literal word `estimate`: the
/// number itself is the body's `input_tokens`, and this header exists to say
/// where that number came from.
const TOKEN_COUNT_HEADER: &str = "x-llmux-token-count";

/// How much loss the client tolerates on a Responses backend.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CompatibilityMode {
    /// Default: serve the narrowly-enumerated lossy requests and report the
    /// loss in headers.
    Compat,
    /// Refuse anything that cannot be carried faithfully.
    Strict,
}

/// Parse [`COMPATIBILITY_HEADER`]. Absent → [`CompatibilityMode::Compat`]; any
/// value outside the two-word vocabulary is an ERROR, never a silent downgrade
/// to the permissive default — a client that asked for `strict` and got compat
/// because it misspelled the mode would be told nothing.
fn compatibility_mode(headers: &HeaderMap) -> Result<CompatibilityMode, String> {
    match headers.get(COMPATIBILITY_HEADER) {
        None => Ok(CompatibilityMode::Compat),
        Some(value) => match value.to_str().unwrap_or_default().trim() {
            "compat" => Ok(CompatibilityMode::Compat),
            "strict" => Ok(CompatibilityMode::Strict),
            _ => Err(format!(
                "{COMPATIBILITY_HEADER} must be `compat` or `strict`"
            )),
        },
    }
}

/// The Responses flavor a backend group speaks. `None` for the groups that
/// serve the Anthropic wire format natively (claude, openrouter) — they are
/// not translated, so this policy does not apply to them — and for gemini,
/// which translates to the Cloud Code `v1internal` envelope rather than to
/// the Responses API (docs/gemini/spec.md §R3).
fn responses_flavor(group: BackendGroup) -> Option<responses_request::ResponsesFlavor> {
    match group {
        BackendGroup::Codex => Some(responses_request::ResponsesFlavor::Codex),
        BackendGroup::Grok => Some(responses_request::ResponsesFlavor::Grok),
        BackendGroup::Claude | BackendGroup::OpenRouter | BackendGroup::Gemini => None,
    }
}

/// Only preflight needs to keep the translated prompt after validation.
struct CompatibilityCheck {
    count_prompt: Option<responses_request::Prompt>,
    report: responses_request::CompatibilityReport,
}

/// Local `400 invalid_request_error` for a request llmux refuses on its own
/// — logged, finished, and returned without touching the upstream.
fn invalid_request_response(
    state: &AppState,
    ctx: &mut ForwardContext,
    account: &AccountId,
    message: &str,
) -> Response {
    ctx.log(format!("=== ERROR ===\n{message}"));
    ctx.flush_log(state);
    ctx.emit_finished(state, Some(account), StatusCode::BAD_REQUEST, None);
    error_response(StatusCode::BAD_REQUEST, "invalid_request_error", message)
}

/// Which translator's compatibility check [`compatibility_gate`] runs.
#[derive(Debug, Clone, Copy)]
enum CompatTarget {
    /// The codex/grok Responses translation (`count_tokens` switches to the
    /// count contract).
    Responses {
        flavor: responses_request::ResponsesFlavor,
        count_tokens: bool,
    },
    /// The gemini Cloud Code translation (`/v1/messages` only).
    Gemini,
}

/// The pre-refresh compatibility gate for one codex/grok/gemini request.
///
/// `Err` is the finished response to return as-is: an unreadable body, an
/// unknown mode, content the flavor cannot represent, or — under `strict` —
/// any issue at all. All of them are HTTP 400s produced BEFORE the credential
/// refresh and before any upstream call, which is the whole point of running
/// here rather than inside the provider's `build_request`. It is boxed because
/// a whole `Response` in the error arm would make every `Ok` carry its size.
fn compatibility_gate(
    state: &AppState,
    ctx: &mut ForwardContext,
    account: &AccountId,
    group: BackendGroup,
    target: CompatTarget,
) -> Result<CompatibilityCheck, Box<Response>> {
    let mode = match compatibility_mode(&ctx.headers) {
        Ok(mode) => mode,
        Err(message) => {
            return Err(Box::new(invalid_request_response(
                state, ctx, account, &message,
            )))
        }
    };
    // A body that will not parse has no honest answer on either path: the
    // relay would 502 on it later, and the count path used to answer "1
    // token" — a fabricated number dressed as a count.
    // Strict clients validate the ORIGINAL controls, including stops. Compat
    // alone permits the narrowly recognized local classifier-stop adapter.
    let checked_body = if mode == CompatibilityMode::Strict {
        &ctx.body[..]
    } else {
        ctx.translated_body()
    };
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(checked_body) else {
        return Err(Box::new(invalid_request_response(
            state,
            ctx,
            account,
            "request body is not valid JSON",
        )));
    };
    let validated = match target {
        CompatTarget::Responses {
            flavor,
            count_tokens: true,
        } => responses_request::prepare_count(&body, flavor)
            .map(|(report, prompt)| (report, Some(prompt))),
        CompatTarget::Responses {
            flavor,
            count_tokens: false,
        } => responses_request::validate_request(&body, flavor, false).map(|report| (report, None)),
        CompatTarget::Gemini => state
            .gemini
            .validate_request(&body)
            .map(|report| (report, None)),
    };
    let (mut report, count_prompt) = match validated {
        Ok(result) => result,
        Err(ProviderError::InvalidRequest(message)) => {
            return Err(Box::new(invalid_request_response(
                state, ctx, account, &message,
            )));
        }
        // Anything else is OUR failure, not the client's — keep the 502
        // taxonomy for it.
        Err(err) => {
            let message = format!("{group} request validation failed: {err}");
            ctx.log(format!("=== ERROR ===\n{message}"));
            ctx.flush_log(state);
            ctx.emit_finished(state, Some(account), StatusCode::BAD_GATEWAY, None);
            return Err(Box::new(error_response(
                StatusCode::BAD_GATEWAY,
                "proxy_error",
                &message,
            )));
        }
    };
    if ctx
        .auto_classifier
        .as_ref()
        .is_some_and(|r| r.omitted_temperature)
    {
        report.omitted_fields.push("temperature");
        report.warnings.push("temperature");
        report.omitted_fields.sort_unstable();
        report.omitted_fields.dedup();
        report.warnings.sort_unstable();
        report.warnings.dedup();
    }
    if ctx.auto_classifier.as_ref().is_some_and(|r| r.local_stop()) {
        report.warnings.push("classifier_local_stop");
        report.warnings.sort_unstable();
        report.warnings.dedup();
    }
    if mode == CompatibilityMode::Strict && !report.warnings.is_empty() {
        let message = format!(
            "{group} cannot serve this request without loss: {}",
            report.warnings.join(", ")
        );
        return Err(Box::new(invalid_request_response(
            state, ctx, account, &message,
        )));
    }
    if !report.warnings.is_empty() {
        log_loss(ctx, group, &report);
    }
    Ok(CompatibilityCheck {
        count_prompt,
        report,
    })
}

/// The operator's half of the machine-readable warning, from the SAME lists
/// the response headers carry. Never an error the user sees.
fn log_loss(
    ctx: &ForwardContext,
    provider: BackendGroup,
    report: &responses_request::CompatibilityReport,
) {
    tracing::warn!(
        %provider,
        id = ctx.activity_id,
        request_id = ctx.request_id,
        omitted = %report.omitted_fields.join(","),
        warnings = %report.warnings.join(","),
        "compatibility: serving a lossy request"
    );
}

/// A model that lost its reasoning still answers, only worse. The backend's
/// note in the answer is the one sign of it.
fn log_left_out(id: u64, account: &AccountId, response: &serde_json::Value) {
    let reasons = affinity::left_out(response);
    if !reasons.is_empty() {
        tracing::warn!(
            id,
            %account,
            reasons = %reasons.join(","),
            "codex did not read reasoning this request sent back"
        );
    }
}

/// The compatibility headers for one report, as `(name, value)` pairs. Empty
/// when nothing was lost — a faithful request carries no headers at all, so
/// their PRESENCE is the signal.
fn compatibility_header_pairs(
    report: Option<&responses_request::CompatibilityReport>,
) -> Vec<(&'static str, String)> {
    let Some(report) = report else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    if !report.omitted_fields.is_empty() {
        pairs.push((OMITTED_FIELDS_HEADER, report.omitted_fields.join(",")));
    }
    if !report.warnings.is_empty() {
        pairs.push((COMPATIBILITY_WARNINGS_HEADER, report.warnings.join(",")));
    }
    pairs
}

/// Stamp the report onto a response the client receives. Applied on BOTH
/// terminal legs (streamed SSE and aggregated JSON) so the same request never
/// reports different losses depending on how the client asked to read it.
fn apply_compatibility_headers(
    headers: &mut HeaderMap,
    report: Option<&responses_request::CompatibilityReport>,
) {
    for (name, value) in compatibility_header_pairs(report) {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    }
}

/// Pool exhausted: 429 + `retry-after` = soonest reset (FR3.5). `eligible` is
/// the in-scope account count — never the whole multi-group pool (issue #71).
fn exhausted_response(retry_after: Option<Duration>, eligible: usize) -> Response {
    let secs = retry_after
        .map(|d| d.as_secs().max(1))
        .unwrap_or(DEFAULT_CLIENT_RETRY_AFTER_SECS);
    let mut response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limit_error",
        &format!("All {eligible} eligible accounts are rate-limited right now; retry in {secs}s."),
    );
    if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// Routing dead-end: the model's backend group has no configured account and
/// `on_empty_group="error"` — a clean Anthropic-shaped 404 not_found_error.
fn not_found_response(message: &str) -> Response {
    error_response(StatusCode::NOT_FOUND, "not_found_error", message)
}

/// Transient upstream failure: 502 + `Connection: close` (see module docs —
/// the axum-feasible equivalent of Node's socket destroy).
fn transient_response(detail: &str) -> Response {
    let mut response = error_response(
        StatusCode::BAD_GATEWAY,
        "proxy_error",
        &format!("transient upstream error: {detail}"),
    );
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

/// A managed Codex client sends `thread-id`, not `metadata.user_id`. Keep its
/// session separate from billing, and never use the shared prompt cache key.
fn picker_session(headers: &HeaderMap, tenant: Option<&str>) -> Option<String> {
    use sha2::{Digest as _, Sha256};
    let table = picker_table(headers)?;
    if !table.split(',').any(|entry| {
        entry.split_once('=').is_some_and(|(id, value)| {
            crate::catalog::codex_limits(id.strip_suffix("[1m]").unwrap_or(id)).is_some_and(
                |(_, max)| value == "?" || value.parse::<u64>().is_ok_and(|n| n > 0 && n <= max),
            )
        })
    }) {
        return None;
    }
    let mut ids = headers.get_all("thread-id").iter();
    let id = ids.next()?.to_str().ok()?;
    if ids.next().is_some()
        || id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(b"llmux-codex-thread-v1\0");
    hash.update(tenant?.as_bytes());
    hash.update([0]);
    hash.update(id.to_ascii_lowercase());
    Some(crate::provider::responses::digest_uuid(
        hash.finalize().into(),
    ))
}

fn picker_table(headers: &HeaderMap) -> Option<&str> {
    let mut entries = headers.get_all(crate::catalog::CODEX_WINDOWS_HEADER).iter();
    let table = entries.next()?.to_str().ok()?;
    (entries.next().is_none() && table.len() <= 2048).then_some(table)
}

/// Forward one client request upstream: buffer the body (needed for retry),
/// then run the lease → refresh → rewrite → send → taxonomy loop until the
/// request is relayed or the pool is exhausted. Once a response starts
/// streaming back, the account is pinned and errors propagate to the client
/// (never switch mid-stream).
pub async fn forward(state: &AppState, req: axum::extract::Request) -> Response {
    let endpoint_origin = ingress::origin(req.uri().path());
    let started = std::time::Instant::now();
    let activity_id = state.next_request_id();
    // Tenant attribution id resolved by the auth gate (multi-tenant #22),
    // riding the request as an extension. Always present on gated requests;
    // `None` only in unit tests that bypass the middleware.
    let tenant = req
        .extensions()
        .get::<crate::proxy::keys::Tenant>()
        .map(|t| t.id.clone());
    let (parts, body) = req.into_parts();
    let path_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string());
    // NOTE: RequestStarted is emitted AFTER the body is buffered + classified
    // (below), not here, so the in-flight row carries its `kind` column and
    // lines up with completed rows (TUI UI-6 item 1). Safe: a body-read failure
    // early-returns with only a RequestFinished (which renders complete on its
    // own), so no start is ever left dangling.
    let body = match axum::body::to_bytes(body, state.config.proxy.max_request_bytes).await {
        Ok(body) => body,
        Err(err) => {
            // A body over `proxy.max_request_bytes` is rejected with 413 before
            // it pins unbounded heap; a genuine read failure stays a 400. Both
            // free the (bounded) buffer and leave the daemon up — other
            // in-flight requests are independent.
            let (status, error_type, message) = if is_length_limit_error(&err) {
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "invalid_request_error",
                    format!(
                        "request body exceeds the {}-byte limit",
                        state.config.proxy.max_request_bytes
                    ),
                )
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    format!("failed to read request body: {err}"),
                )
            };
            state.emit(ActivityEvent::RequestFinished {
                id: activity_id,
                endpoint: endpoint_origin,
                method: parts.method.to_string(),
                path: path_query,
                account: None,
                pool: None,
                status: status.as_u16(),
                duration: started.elapsed(),
                tokens: None,
                group: None,
                model: None,
                context_model: None,
                codex_context_window: None,
                codex_session_id: None,
                effort: None,
                fast: Some(false),
                ttfb_ms: None,
                ttft_ms: None,
                gen_ms: None,
                aborted: false,
                // Body never read → no metering identity; metered as unknown.
                user_id: None,
                kind: None,
                excerpt: None,
                tenant,
                sub_usage: Vec::new(),
                price_class: crate::pricing::PriceClass::NON_INFERENCE,
            });
            // The Gemini API answers in its own envelope; Messages and
            // Responses keep the Anthropic shape they always had here.
            if endpoint_origin == crate::tui::Endpoint::Google {
                return ingress::error(endpoint_origin, status, &message);
            }
            return error_response(status, error_type, &message);
        }
    };
    let early_error = |status: StatusCode, detail: &str| {
        state.emit(ActivityEvent::RequestFinished {
            id: activity_id,
            endpoint: endpoint_origin,
            method: parts.method.to_string(),
            path: path_query.clone(),
            account: None,
            pool: None,
            status: status.as_u16(),
            duration: started.elapsed(),
            tokens: None,
            group: None,
            model: crate::routing::model_from_body(&body),
            context_model: None,
            codex_context_window: None,
            codex_session_id: None,
            effort: None,
            fast: Some(false),
            ttfb_ms: None,
            ttft_ms: None,
            gen_ms: None,
            aborted: false,
            user_id: None,
            kind: None,
            excerpt: None,
            tenant: tenant.clone(),
            sub_usage: Vec::new(),
            price_class: crate::pricing::PriceClass::NON_INFERENCE,
        });
        ingress::error(endpoint_origin, status, detail)
    };
    let ingress_body = body.clone();
    // From here on `body` is the Messages-shaped body the shared routing,
    // metering and activity paths read; a non-Messages client's own body
    // rides along as its native input.
    let (body, native) =
        match ingress::decode(endpoint_origin, &parts.method, parts.uri.path(), &body) {
            Ok(decoded) => decoded,
            Err((status, detail)) => return early_error(status, &detail),
        };
    // Resolve only the opaque label on an assistant text block. The serving
    // adapter still checks provider ownership; raw capture keeps ingress_body.
    let body = if native.is_none()
        && claude_cli(&parts.headers)
        && parts.uri.path() == "/v1/messages"
        && parts.method == Method::POST
        && std::str::from_utf8(&body).is_ok_and(|s| s.contains("ref:"))
    {
        restore_late_phases(state, tenant.as_deref(), body)
    } else {
        body
    };
    let log_enabled = state.logger.is_some();
    // Parse the model once (body is buffered) and classify to a backend group.
    // Routing disabled ⇒ group = None (legacy single-slot path); the
    // classifier is not consulted on the forward path in that case.
    let model = crate::routing::model_from_body(&body);
    // Keyless per-client metering identity (issue #32): parsed once from the
    // buffered body, same pattern as `model`. The auto-mode adapter also uses
    // its normalized session component to isolate the main-model context.
    let user_id = crate::routing::user_id_from_body(&body);
    let codex_session_id = if endpoint_origin == crate::tui::Endpoint::OpenAi && user_id.is_none() {
        picker_session(&parts.headers, tenant.as_deref())
    } else {
        None
    };
    // Message-kind + input excerpt (TUI UI-3 U1): same parse-once-at-entry
    // pattern; rides the RequestFinished event for the activity feed.
    let classified = crate::proxy::classify::classify(&path_query, &body);
    // Superseded-id float (Haiku 4.5 → the `haiku` owner): the SAME predicate
    // the anthropic provider applies to these bytes, decided once here so the
    // activity record names the model that actually serves the request. The
    // Responses ingress floats aliases only (Agent SDK path). The predicate
    // only matters when the model IS a superseded id, so check that first on
    // the already-extracted `model`: every other request (1M-context bodies
    // included) skips the extra full parse, with the same result.
    let superseded_float = model
        .as_deref()
        .is_some_and(|m| crate::catalog::resolve_superseded_claude_id(m).is_some())
        && native.is_none()
        && crate::provider::anthropic::body_floats_superseded_ids(&body);
    let mut group = if state
        .settings_live
        .routing_enabled
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        Some(state.classifier.classify(model.as_deref()))
    } else {
        None
    };
    let mut auto_classifier = None;
    if let Some(request_group) =
        group.filter(|_| parts.method == Method::POST && parts.uri.path() == "/v1/messages")
    {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) {
            let task = super::internal_requests::task(&value, classified.kind);
            let hint = if matches!(
                task,
                Some(super::internal_requests::Task::Quota | super::internal_requests::Task::Title)
            ) && super::internal_requests::fresh_launch(
                parts
                    .headers
                    .get(super::internal_requests::LAUNCH_TIME_HEADER)
                    .and_then(|h| h.to_str().ok()),
                super::raw_io::now_ms(),
            ) {
                parts
                    .headers
                    .get(super::internal_requests::LAUNCH_MODEL_HEADER)
                    .and_then(|v| v.to_str().ok())
            } else {
                None
            };
            // A title can start before its session's first main turn, with no
            // warmup (after `/clear`): wait, bounded, for that main turn so the
            // title follows the session's model. The launch hint above was
            // judged at arrival, so the wait cannot expire it.
            if task == Some(super::internal_requests::Task::Title) {
                wait_for_first_main(state, tenant.as_deref(), &value).await;
            }
            let (monitor, main) = state
                .auto_classifier_sessions
                .lock()
                .map(|mut sessions| {
                    let monitor =
                        sessions.observe(tenant.as_deref(), &value, request_group, started);
                    (
                        monitor,
                        sessions.main_group(tenant.as_deref(), &value, hint),
                    )
                })
                .unwrap_or((None, None));
            // One rule (`.prd/27`): in a Codex or Grok main session, a
            // recognized harness request naming a Claude tier is served by
            // the main provider's model for that tier.
            let grok_pin = state.grok.model();
            let config = &state.config.claude_code;
            let candidate = if let Some(main) = monitor {
                super::internal_requests::monitor_target(&value, main, config, &grok_pin)
                    .map(|target| super::auto_classifier::Route::monitor(&value, target))
            } else if let Some(main) = main {
                task.and_then(|task| {
                    super::internal_requests::target(&value, task, main, config, &grok_pin)
                        .map(|target| super::internal_requests::route(&value, task, target))
                })
            } else {
                None
            };
            if let Some(candidate) = candidate {
                match candidate {
                    Ok(route) => {
                        let (effective_model, effort, _) = route.meta();
                        tracing::info!(requested_model = model.as_deref().unwrap_or("<none>"),
                            target_alias = %route.target.body_model(), effective_model = %effective_model,
                            effort = effort.as_deref().unwrap_or("<client>"), group = %route.group(),
                            kind = classified.kind, reason = "non_claude_main_session_harness_request",
                            "routing Claude Code harness request to the main provider's tier model");
                        group = Some(route.group());
                        auto_classifier = Some(route);
                    }
                    Err(message) => {
                        state.emit(ActivityEvent::Error {
                            context: Some("claude_code".into()),
                            message: message.into(),
                        });
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            message,
                        );
                    }
                }
            }
        }
    }
    // Audio input (`.prd/29-audio-input.md`): a clip reaches only a model
    // whose catalog row lists `audio`, judged on the model that will serve
    // the request — the harness reroute's target when there is one.
    let mut native = native;
    let mut body = body;
    if crate::audio::may_carry_audio(&ingress_body) {
        let (served, takes_audio) = audio_target(
            state,
            &body,
            model.as_deref(),
            group,
            auto_classifier.as_ref(),
        );
        if let Some(ingress::NativeInput::Responses(input)) = native.as_mut() {
            if let Err(detail) = crate::audio::gate_responses(input, &served, takes_audio) {
                return early_error(StatusCode::BAD_REQUEST, &detail);
            }
        } else if native.is_none() && !takes_audio {
            // An audio model's clips are checked by the Codex translator
            // (format, size, user role); only a model without audio needs the
            // body parsed here.
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) {
                let helper = auto_classifier.is_some()
                    || matches!(
                        super::internal_requests::task(&value, classified.kind),
                        Some(
                            super::internal_requests::Task::Quota
                                | super::internal_requests::Task::Title
                                | super::internal_requests::Task::Status
                        )
                    );
                let mut value = value;
                match crate::audio::gate_messages(&mut value, &served, helper) {
                    Ok(false) => {}
                    Ok(true) => {
                        body = Bytes::from(value.to_string());
                        if let Some(route) = auto_classifier.as_mut() {
                            if let Ok(mut route_body) =
                                serde_json::from_slice::<serde_json::Value>(&route.body)
                            {
                                if crate::audio::strip_audio(&mut route_body) {
                                    route.body = Bytes::from(route_body.to_string());
                                }
                            }
                        }
                    }
                    Err(detail) => return early_error(StatusCode::BAD_REQUEST, &detail),
                }
            }
        }
    }
    // Now that the body is classified, announce the in-flight row WITH its kind
    // so its `kind` column aligns with the completed rows (TUI UI-6 item 1).
    state.emit(ActivityEvent::RequestStarted {
        id: activity_id,
        endpoint: endpoint_origin,
        method: parts.method.to_string(),
        path: path_query.clone(),
        kind: Some(classified.kind.to_string()),
        // Identity + input ride the START too (activity in-flight identity):
        // all three are already resolved above, and the running row needs them
        // to render the same Name / session label / input excerpt cells its
        // eventual completed row renders. Cloned — the originals move into
        // `ctx` just below.
        user_id: user_id.clone(),
        codex_session_id: codex_session_id.clone(),
        tenant: tenant.clone(),
        excerpt: classified.excerpt.clone(),
    });
    let mut ctx = ForwardContext {
        endpoint_origin,
        native: native.clone(),
        ingress_body,
        native_account: None,
        native_upstream: None,
        method: parts.method,
        path_query,
        headers: parts.headers,
        body,
        codex_effort_body: std::sync::OnceLock::new(),
        request_id: state
            .logger
            .as_ref()
            .map(|l| l.next_request_id())
            .unwrap_or_default(),
        log_enabled,
        sections: Vec::new(),
        activity_id,
        started,
        dispatched: None,
        model,
        user_id,
        codex_session_id,
        tenant,
        kind: Some(classified.kind.to_string()),
        excerpt: classified.excerpt,
        group,
        served_by: None,
        served_pool: None,
        superseded_float,
        compatibility: None,
        auto_classifier,
        gemini_converter: None,
        reasoning: None,
    };
    if log_enabled && !ctx.body.is_empty() {
        ctx.log(format!(
            "=== REQUEST BODY ({} bytes) ===\n{}",
            ctx.body.len(),
            body_excerpt(&ctx.ingress_body)
        ));
    }
    // Claude Code → gemini is refused HERE in the common case: the classified
    // group is final and nothing is leased or sent upstream yet. A request
    // that only lands on gemini AFTER the lease (routing off, or
    // `on_empty_group="fallback"`) is caught by the backstop in the loop.
    if ctx.is_claude_code_gemini(ctx.group) {
        return ctx.claude_code_gemini_refusal(state, None);
    }
    let mut response = if ctx.auto_classifier.as_ref().is_some_and(|r| r.is_monitor()) {
        // One wall-clock deadline covers queueing, retries, headers and body.
        // Cancellation drops the lease; no partial verdict has been exposed.
        match tokio::time::timeout(
            super::auto_classifier::DEADLINE,
            run_taxonomy_loop(state, &mut ctx),
        )
        .await
        {
            Ok(response) => response,
            Err(_) => {
                ctx.emit_finished(state, None, StatusCode::GATEWAY_TIMEOUT, None);
                error_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    "api_error",
                    "auto classifier timed out without a verdict",
                )
            }
        }
    } else {
        run_taxonomy_loop(state, &mut ctx).await
    };
    apply_compatibility_headers(response.headers_mut(), ctx.compatibility.as_ref());
    if let Some(native) = native {
        let meta = ctx.finished_meta(state);
        let capture = if state
            .settings_live
            .raw_io_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            state.raw_io_path.clone().map(|path| ingress::Capture {
                path,
                id: ctx.activity_id,
                group: meta.group,
                model: meta.model,
                account: ctx.native_account.clone(),
                pool: ctx
                    .native_account
                    .as_ref()
                    .and(ctx.served_pool.as_ref())
                    .map(|pool| pool.0.clone()),
                started: ctx.started,
                request: ctx.ingress_body.clone(),
                request_headers: redacted_header_pairs(&ctx.headers),
                max_body: state.config.raw_io.max_body_bytes,
                upstream: ctx.native_upstream.clone(),
            })
        } else {
            None
        };
        // Carry the actual lease across the return boundary, never a header
        // or a guess based on the requested model (which may have retried).
        if let Some(served) = ctx.served_by {
            response.extensions_mut().insert(served);
        }
        ingress::adapt(response, native, capture).await
    } else {
        response
    }
}

/// The model that will serve this request and whether it takes audio
/// (`.prd/29-audio-input.md`): the harness reroute's target, else the
/// requested model's group — on codex the slug actually sent upstream
/// (aliases and `[1m]` resolved). Only codex models take audio.
fn audio_target(
    state: &AppState,
    body: &[u8],
    model: Option<&str>,
    group: Option<BackendGroup>,
    route: Option<&super::auto_classifier::Route>,
) -> (String, bool) {
    if let Some(route) = route {
        let (served, _, _) = route.meta();
        let takes = route.group() == BackendGroup::Codex && crate::catalog::takes_audio(&served);
        return (served, takes);
    }
    let group = group.unwrap_or_else(|| state.classifier.classify(model));
    if group == BackendGroup::Codex {
        let (served, _, _) = state.codex.request_meta(body);
        let takes = crate::catalog::takes_audio(&served);
        return (served, takes);
    }
    (model.unwrap_or("<none>").to_string(), false)
}

/// Poll (25 ms) until the request's session has a recorded main turn or
/// warmup, at most [`super::auto_classifier::FIRST_MAIN_WAIT`]. Requests with
/// no session identity and already-known sessions return at once. The lock is
/// never held across an await.
async fn wait_for_first_main(state: &AppState, tenant: Option<&str>, body: &serde_json::Value) {
    let deadline = tokio::time::Instant::now() + super::auto_classifier::FIRST_MAIN_WAIT;
    loop {
        let awaiting = state
            .auto_classifier_sessions
            .lock()
            .map(|sessions| sessions.awaiting_first_main(tenant, body))
            .unwrap_or(false);
        if !awaiting || tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The upstream request for a native-ingress body on the backend that serves
/// it natively ([`ingress::native_group`]), with the endpoint it goes to and
/// how its answer is relayed (`translate_stream`): Responses goes to the
/// Codex subscription gateway as Responses and is relayed byte for byte
/// (`None`); a Gemini API body goes to Cloud Code in its envelope and is
/// relayed through the transform relay (`Some(true)`), whose
/// [`TranslateConverter::GenAi`] unwraps the Cloud Code frames and reads the
/// usage on the way.
fn native_request(
    state: &AppState,
    native: &ingress::NativeInput,
    credential: &AccountCredential,
) -> Result<(ProviderRequest, String, Option<bool>), ProviderError> {
    match native {
        ingress::NativeInput::Responses(input) => state
            .codex
            .build_responses_request(input, credential)
            .map(|req| (req, state.codex.endpoint().to_string(), None)),
        ingress::NativeInput::GenAi { model, body, .. } => state
            .gemini
            .build_native_request(model, super::genai::effort(body), body, credential)
            .map(|req| (req, state.gemini.endpoint().to_string(), Some(true))),
    }
}

async fn run_taxonomy_loop(state: &AppState, ctx: &mut ForwardContext) -> Response {
    let snapshot = state.pool.snapshot();
    let accounts = snapshot.accounts.len();
    // Claude Code's per-session "quota" status ping (classify kind `quota`)
    // gets ONE attempt, no pool sweep and no grace park (Z 2026-07-15,
    // startup-set bug): the ratelimit headers it wants are per-account anyway,
    // so failing over 9 accounts for a status probe only fanned one client
    // ping into a 429 row per account on every session start.
    let status_probe = ctx.kind.as_deref() == Some("quota");
    let max_switches = if status_probe { 0 } else { accounts.max(1) };
    let mut switches = 0usize;
    let mut same_account_waits = 0u32;
    // In-request grace parks when the pool is only cooldown-blocked and
    // recovery is imminent (issue #71 F5): each park waits out the soonest
    // cooldown (at most MAX_EXHAUST_PARK) and a request may park REPEATEDLY —
    // an org-level 429 burst frees accounts one by one, so a single park wakes
    // into a still-parked pool (2026-07-10 incident). The accumulated parked
    // time is capped by EXHAUST_PARK_BUDGET; past it (or when recovery is not
    // imminent) the request takes the deliberate transient-502 fallback below.
    let mut exhaust_parked = Duration::ZERO;
    let mut exhaust_parks = 0u32;
    // Accounts already granted their one forced post-401 refresh.
    let mut force_refreshed: HashSet<AccountId> = HashSet::new();
    // Accounts this request has hit with a retry-after-LESS 429 (the None
    // branch below). When this set covers every leasable candidate the request
    // has swept the whole pool and must pace, not hammer (2026-07-13 incident;
    // see `should_park_swept`). Only retry-after-less 429s populate it —
    // retry-after 429s and other errors are unrelated.
    let mut swept: HashSet<AccountId> = HashSet::new();

    // The pools this request walks, in order (`.prd/28` rule 2, trace T1 3b):
    // read ONCE from the live routing, so an order written mid-request binds
    // the next request. A request the auth gate never tagged is keyless
    // loopback (`local`).
    let order = state
        .pool_routing
        .order_for(ctx.tenant.as_deref().unwrap_or("local"));

    // Resolve the effective routing group, applying `on_empty_group` when no
    // pool of the walk has an account of the model's group. `None` = legacy
    // path.
    let group = match resolve_group(state, ctx, &snapshot, &order) {
        Ok(group) => group,
        Err(response) => return *response,
    };
    ctx.reasoning = ctx.reasoning_sent_back(group);

    // Fable-scope classification of this request (fable-usage W2): a Fable
    // request is additionally gated by an account's Fable-scoped cooldown /
    // preemptive Fable-critical exclusion, so a Fable-exhausted account is
    // skipped for Fable while it keeps serving non-Fable traffic. Non-Fable
    // requests ignore all Fable-scoped state (unchanged behavior).
    let scope = if crate::routing::is_fable_model(ctx.model.as_deref()) {
        select::RequestScope::Fable
    } else {
        select::RequestScope::NonFable
    };

    // On-demand idle probe (issue #21): real traffic to this group is the
    // trigger to populate any windowless sibling account's 7d data, so the
    // scheduler ranks/displays them accurately. Fully gated (kill-switch +
    // per-account cooldown) and spawned — a no-op when disabled, never adds
    // latency to this request.
    state.trigger_idle_probes(group);

    loop {
        // Live params for every attempt: a setting changed while this request
        // waited between attempts (save mode turned on, a ceiling moved) must
        // bind its next lease, as a pause does through the pool state.
        let params = state.select_params();
        // 1. Walk the pools: lease the first lane that can serve — the account
        // that holds the request's reasoning when it can serve there (issue
        // #392), else the lane's current (evaluate on demand when none). Every
        // attempt starts at the first lane again, so a recovered subscription
        // is used again.
        let holders = ctx.reasoning.as_ref().map_or_else(Vec::new, |sent_back| {
            state
                .reasoning
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .holders(sent_back)
        });
        let lease = match acquire_walk(state, &order, group, &params, scope, &swept, &holders) {
            Ok(lease) => {
                // Forensics for the multi-park path: one quiet line per park
                // episode when the pool recovered after grace park(s) — never
                // one line per park.
                if exhaust_parks > 0 {
                    tracing::debug!(
                        parks = exhaust_parks,
                        parked_ms = exhaust_parked.as_millis() as u64,
                        "pool recovered after in-request exhaustion grace park(s)"
                    );
                    // Reset the episode counter (not the budget) so a later
                    // fallback logs only its own episode.
                    exhaust_parks = 0;
                }
                lease
            }
            Err(info) => match info.kind {
                select::ExhaustionKind::CooldownBlocked {
                    min_expiry,
                    upstream_mandated: false,
                } => {
                    // Transient park, NOT quota exhaustion: the pool recovers
                    // in seconds. While recovery is imminent, wait it out
                    // in-request (issue #71 F5) — repeatedly, because a burst
                    // frees accounts one by one — accumulating parked time up
                    // to EXHAUST_PARK_BUDGET. Budget spent or recovery not
                    // imminent → the same transient 502 as the switch-cap
                    // exit below, so the client retries promptly instead of
                    // honoring a bogus half-hour retry-after. A status probe
                    // never parks — the harness wants an answer now, not in
                    // ~5s, and it retries on its own cadence anyway.
                    if !status_probe && should_park_exhausted(min_expiry, exhaust_parked) {
                        exhaust_parked += min_expiry;
                        exhaust_parks += 1;
                        tokio::time::sleep(min_expiry).await;
                        continue;
                    }
                    if exhaust_parks > 0 {
                        tracing::info!(
                            id = ctx.activity_id,
                            parks = exhaust_parks,
                            parked_ms = exhaust_parked.as_millis() as u64,
                            "exhaustion grace parks did not outlast the burst; answering transient 502"
                        );
                    }
                    ctx.log(
                        "=== ERROR ===\nall eligible accounts transiently rate-limited".to_string(),
                    );
                    ctx.flush_log(state);
                    state.emit(ActivityEvent::Error {
                        context: Some("scheduler".into()),
                        message: format!(
                            "{} eligible account(s) transiently rate-limited; recovers in ~{}s",
                            info.eligible,
                            min_expiry.as_secs().max(1)
                        ),
                    });
                    ctx.emit_finished(state, None, StatusCode::BAD_GATEWAY, None);
                    return transient_response(
                        "upstream is temporarily rate-limiting (not a usage limit)",
                    );
                }
                _ => {
                    // Real exhaustion (quota windows) or upstream-mandated
                    // retry-after parks: a 429 carrying the honest wait —
                    // `info.retry_after` is the soonest recovery over the
                    // walked lanes ([`combine_exhaustion`]): mandated park
                    // expiries and window resets.
                    ctx.log("=== ERROR ===\nall accounts exhausted".to_string());
                    ctx.flush_log(state);
                    state.emit(ActivityEvent::Error {
                        context: Some("scheduler".into()),
                        message: format!("all {} in-scope account(s) exhausted", info.eligible),
                    });
                    ctx.emit_finished(state, None, StatusCode::TOO_MANY_REQUESTS, None);
                    return exhausted_response(info.retry_after, info.eligible);
                }
            },
        };
        let account = lease.account_id().clone();
        let mut credential = lease.credential().clone();
        // The lane that served the lease, recorded under the lease's own
        // lock: every later scheduler call for this request uses it (trace T1
        // 3d), and the activity rows name its pool.
        let lane = lease.lane().clone();
        ctx.served_pool = Some(lane.pool.clone());
        // Routing invariant ([`lease_mismatch`]): a mismatch is a routing bug
        // (the scheduler handed back an out-of-walk, out-of-pool or
        // out-of-group account), never served.
        let leased_group = BackendGroup::from_kind(credential.kind());
        let mismatch = lease_mismatch(
            &account,
            &lane,
            lease.account_pool(),
            leased_group,
            group,
            &order,
        );
        if let Some(mismatch) = mismatch {
            tracing::error!(
                id = ctx.activity_id,
                account = %account, ?group, ?leased_group, ?lane,
                "routing bug: leased account does not match the request's lanes"
            );
            ctx.log(format!("=== ERROR ===\nrouting bug: {mismatch}"));
            ctx.flush_log(state);
            drop(lease);
            ctx.emit_finished(
                state,
                Some(&account),
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
            );
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "proxy_error",
                "internal routing error: account/group mismatch",
            );
        }
        if let Some(home) = holders.first().filter(|home| **home != account) {
            tracing::info!(
                id = ctx.activity_id, %home, %account, pool = %lane.pool,
                "request served away from the account that holds its reasoning; that reasoning is not read"
            );
        }
        // One-line routing trace: model → group → pool → account.
        tracing::info!(
            id = ctx.activity_id,
            model = ctx.model.as_deref().unwrap_or("<none>"),
            group = group.map(|g| g.as_str()).unwrap_or("legacy"),
            pool = %lane.pool,
            account = %account,
            "routing: model={} -> group={} -> pool={} -> account={}",
            ctx.model.as_deref().unwrap_or("<none>"),
            group.map(|g| g.as_str()).unwrap_or("legacy"),
            lane.pool,
            account,
        );
        // Served (group, model, effort, fast) for in-flight attribution
        // (req11), see `ForwardContext::routed_meta`.
        let FinishedMeta {
            group: served_group,
            model: served_model,
            effort: served_effort,
            fast: served_fast,
        } = ctx.routed_meta(state, BackendGroup::from_kind(credential.kind()));
        state.emit(ActivityEvent::RequestRouted {
            id: ctx.activity_id,
            account: account.0.clone(),
            group: served_group,
            model: served_model,
            effort: served_effort,
            fast: served_fast,
            pool: Some(lane.pool.0.clone()),
        });

        // The group that will serve this request. Computed HERE — before the
        // refresh — because the compatibility gate below needs it; step 4
        // reuses the same value (a token refresh never changes a credential's
        // kind).
        let served = group.unwrap_or_else(|| BackendGroup::from_kind(credential.kind()));
        // Backstop for the early Claude Code → gemini gate: routing off (the
        // served group comes from the leased credential) and
        // `on_empty_group="fallback"` (the resolved group differs from the
        // classified one) both learn the group only here. Refused before the
        // project lookup, compatibility gate, refresh and upstream send.
        if ctx.is_claude_code_gemini(Some(served)) {
            drop(lease);
            return ctx.claude_code_gemini_refusal(state, Some(&account));
        }
        let request_path = ctx.path_query.split('?').next().unwrap_or("").to_string();
        let count_tokens = super::classify::is_token_count(&request_path);

        // 2. Responses compatibility gate (codex/grok), BEFORE the refresh:
        // a request the flavor cannot carry is answered locally, so a doomed
        // request never spends a token grant or an upstream call. The count
        // path is answered here too — it makes no upstream call, so it must
        // not refresh either (a local estimate is not worth a token grant).
        // Only the two endpoints these accounts actually serve are gated;
        // anything else keeps falling through to the 501 in step 4. Gemini
        // runs its own translator's check on `/v1/messages` only (its count
        // stays the legacy local estimate in step 4), which also answers a
        // body the adapter refuses before any refresh or project lookup.
        let gate = match responses_flavor(served) {
            Some(flavor) if count_tokens || request_path == "/v1/messages" => {
                Some(CompatTarget::Responses {
                    flavor,
                    count_tokens,
                })
            }
            None if served == BackendGroup::Gemini && request_path == "/v1/messages" => {
                Some(CompatTarget::Gemini)
            }
            _ => None,
        };
        if let Some(target) = gate {
            match compatibility_gate(state, ctx, &account, served, target) {
                Ok(check) => {
                    if let Some(prompt) = check.count_prompt {
                        ctx.served_by = Some(served);
                        drop(lease);
                        let Ok(estimate) = count_prompt(prompt).await else {
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            return error_response(
                                StatusCode::BAD_GATEWAY,
                                "proxy_error",
                                "local token estimate unavailable",
                            );
                        };
                        return translate_count_tokens_response(
                            state,
                            ctx,
                            &account,
                            served,
                            Some(estimate),
                        );
                    }
                    ctx.compatibility = Some(check.report);
                }
                Err(response) => {
                    drop(lease);
                    return *response;
                }
            }
        }

        // A legacy retry can switch providers. Only this lease's translation,
        // report and capture hints belong to the attempt we are about to send.
        let mut translated = None;
        // Validate and send against the same model and effort, even if the
        // operator changes the pin while this lease refreshes its token.
        let grok_shape =
            (ctx.native.is_some() && served == BackendGroup::Grok).then(|| state.grok.shape());
        if let Some(native) = &ctx.native {
            ctx.served_by = Some(served);
            ctx.native_account = None;
            ctx.native_upstream = None;
            ctx.gemini_converter = None;
            ctx.compatibility = None;
            let mode = if ctx.responses_input().is_some() {
                match compatibility_mode(&ctx.headers) {
                    Ok(mode) => mode,
                    Err(detail) => return invalid_request_response(state, ctx, &account, &detail),
                }
            } else {
                CompatibilityMode::Compat
            };
            let mut report = responses_request::CompatibilityReport::default();
            if ingress::native_group(native) != Some(served) {
                let prepared = match ingress::messages_request(native, served, &state.gemini) {
                    Ok(prepared) => prepared,
                    Err(detail) => return invalid_request_response(state, ctx, &account, &detail),
                };
                report = prepared.report;
                if let (Some(shape), Some(requested)) = (
                    grok_shape.as_ref(),
                    native
                        .responses()
                        .and_then(|input| input.pointer("/reasoning/effort"))
                        .and_then(serde_json::Value::as_str),
                ) {
                    let (_, effective) =
                        crate::provider::grok::effective_request_meta(&prepared.body, shape);
                    if effective.as_deref().unwrap_or("none") != requested {
                        report.warn("reasoning.effort");
                    }
                }
                translated = Some(prepared.body);
            } else if ctx
                .responses_input()
                .is_some_and(|v| !v["max_output_tokens"].is_null())
            {
                // Already validated by Responses decode; native Codex omits it.
                report.omit("max_output_tokens");
            }
            if !report.is_empty() {
                let report = report.finish();
                if mode == CompatibilityMode::Strict {
                    return invalid_request_response(
                        state,
                        ctx,
                        &account,
                        &format!("backend cannot preserve: {}", report.warnings.join(",")),
                    );
                }
                log_loss(ctx, served, &report);
                ctx.compatibility = Some(report);
            }
        }

        // 3. Proactive refresh: oauth-style tokens (anthropic oauth AND
        // codex chatgpt tokens) expiring within 5 minutes.
        if let Some(expires_at_ms) = refreshable_expiry(&credential) {
            if expiring_soon(expires_at_ms) {
                match refresh_credential(
                    state,
                    &account,
                    &credential,
                    lease.fingerprint(),
                    "request_expiry_refresh",
                )
                .await
                {
                    RefreshOutcome::Refreshed(fresh) => credential = fresh,
                    // A re-login replaced this account's credential mid-refresh
                    // (relogin-trace B2): re-lease so the request goes out with
                    // what the pool holds NOW, counted like any other retry so
                    // the loop stays bounded.
                    RefreshOutcome::Superseded => {
                        drop(lease);
                        switches += 1;
                        if switches > max_switches {
                            ctx.flush_log(state);
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            return error_response(
                                StatusCode::BAD_GATEWAY,
                                "proxy_error",
                                "account retries exhausted (credential replaced during refresh)",
                            );
                        }
                        continue;
                    }
                    // No OAuth client configured: nothing was sent and the
                    // account is fine. Still-valid token → serve with it;
                    // already expired → answer with the fix, never bench.
                    RefreshOutcome::Misconfigured { message } => {
                        state.emit(ActivityEvent::Error {
                            context: Some("refresh".into()),
                            message: format!("{account}: {message}"),
                        });
                        if expires_at_ms <= now_epoch_ms() {
                            ctx.log(format!("=== ERROR ===\n{message}"));
                            ctx.flush_log(state);
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            drop(lease);
                            return error_response(
                                StatusCode::BAD_GATEWAY,
                                "proxy_error",
                                &message,
                            );
                        }
                    }
                    RefreshOutcome::Permanent {
                        detail,
                        status,
                        cause,
                    } => {
                        // Only bench if the dead refresh token is still the
                        // account's live credential (relogin-trace B1).
                        state.record_auth_failure(
                            &account,
                            lease.fingerprint(),
                            Some(status),
                            "proactive refresh permanently rejected",
                            cause,
                        );
                        state.emit(ActivityEvent::Error {
                            context: Some("refresh".into()),
                            message: format!(
                                "{account}: refresh token dead ({detail}); re-login required"
                            ),
                        });
                        drop(lease);
                        switches += 1;
                        if switches > max_switches {
                            ctx.flush_log(state);
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            return error_response(
                                StatusCode::BAD_GATEWAY,
                                "proxy_error",
                                "account retries exhausted (token refresh failed)",
                            );
                        }
                        continue;
                    }
                    // Transient refresh failure: try the old token; a 401
                    // lands in the forced-refresh path below.
                    RefreshOutcome::Failed { .. } => {}
                }
            }
        }

        // 3b. Lazy gemini project (docs/gemini/spec.md §R5): an imported
        // account has no Cloud Code project until its first request resolves
        // one via `loadCodeAssist`. Runs AFTER the refresh so the lookup
        // carries a live access token, and only for a request that goes
        // upstream (count_tokens is a local estimate, other paths are 501s).
        let goes_upstream = ctx.native.is_some() || request_path == "/v1/messages";
        let project = if goes_upstream {
            let lookup = gemini_project::ProjectLookup {
                client: &state.client,
                upstream: &state.config.gemini.upstream,
                user_agent: &state.config.gemini.user_agent,
                pool: &state.pool,
                config_path: state.config_path.as_deref(),
            };
            gemini_project::ensure_project(&lookup, &account, &credential).await
        } else {
            GeminiProject::Ready
        };
        match project {
            GeminiProject::Ready => {}
            GeminiProject::Resolved {
                credential: fresh, ..
            } => credential = fresh,
            // A re-login replaced the credential mid-lookup: re-lease, the
            // same bounded retry as a superseded refresh.
            GeminiProject::Superseded => {
                drop(lease);
                switches += 1;
                if switches > max_switches {
                    ctx.flush_log(state);
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        "proxy_error",
                        "account retries exhausted (credential replaced during project lookup)",
                    );
                }
                continue;
            }
            // Never benched: the account may be fine and the lookup a blip.
            GeminiProject::Failed(err) => {
                let message = gemini_project::failure_message(&err);
                ctx.log(format!("=== ERROR ===\n{message}"));
                ctx.flush_log(state);
                state.emit(ActivityEvent::Error {
                    context: Some("upstream".into()),
                    message: format!("{account}: {message}"),
                });
                ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                drop(lease);
                return error_response(StatusCode::BAD_GATEWAY, "proxy_error", &message);
            }
        }

        // 4. Non-anthropic accounts (codex, grok, openrouter, gemini) serve the
        // Messages API only: count_tokens is answered locally with an
        // estimate (no upstream equivalent); any other endpoint is a clear
        // 501.
        //
        // With routing ON the translate path is driven by the request's GROUP
        // — which, by the invariant asserted above, always matches the leased
        // credential's kind. With routing OFF (`group` is `None`) it falls
        // back to the legacy credential check (translate accounts stay the
        // cross-group overflow pool). `served` was resolved before the refresh
        // (the compatibility gate needed it).
        //
        // Two INDEPENDENT questions, each owned by an exhaustive predicate on
        // `BackendGroup` so a new group cannot answer one and silently
        // inherit the other (see routing.rs — that conflation already cost one
        // defect in this very feature).
        //   - needs_body_translation: codex/grok/gemini. OpenRouter serves the
        //     Anthropic Messages format natively, so it rides the passthrough
        //     branch below with a different endpoint, credential and a
        //     `model`-field rewrite — no converter, no SSE transform.
        //   - serves_messages_only: every non-anthropic group, openrouter
        //     included — no count_tokens sibling upstream.
        let is_translate = served.needs_body_translation();
        let messages_only = served.serves_messages_only();
        // Record the served provider so the activity log can show the right
        // group/model/effort even on the legacy (routing-off) path.
        ctx.served_by = Some(served);
        if messages_only && ctx.native.is_none() {
            let path = request_path.as_str();
            if count_tokens {
                // OpenRouter and gemini: the Responses flavors already
                // answered their count above (pre-refresh), so this arm is
                // the unchanged legacy estimate for the groups the
                // compatibility policy does not cover.
                drop(lease);
                return translate_count_tokens_response(state, ctx, &account, served, None);
            }
            if path != "/v1/messages" {
                drop(lease);
                ctx.log(format!(
                    "=== ERROR ===\n{served} account cannot serve {path}"
                ));
                ctx.flush_log(state);
                ctx.emit_finished(state, Some(&account), StatusCode::NOT_IMPLEMENTED, None);
                return error_response(
                    StatusCode::NOT_IMPLEMENTED,
                    "not_supported_error",
                    &format!("{served} accounts only serve /v1/messages (requested {path})"),
                );
            }
        }

        // 5. Rewrite + send via the provider hooks (codex: translate the
        // Anthropic body into a Responses API request).
        let rewrite_error = |state: &AppState, ctx: &mut ForwardContext, err: String| {
            ctx.log(format!("=== ERROR ===\nprovider rewrite failed: {err}"));
            ctx.flush_log(state);
            error_response(
                StatusCode::BAD_GATEWAY,
                "proxy_error",
                &format!("request rewrite failed: {err}"),
            )
        };
        // `Some(client_stream)` marks the translate (codex/grok) transform
        // path; `None` is the untouched byte-identity passthrough.
        let mut translate_stream: Option<bool> = None;
        // A native-ingress body goes to its native backend as it is
        // ([`ingress::native_group`]); every other backend is handed its
        // Messages translation and takes the same arm a Messages client would.
        let serves_native = ctx.native.is_some() && translated.is_none();
        // `Some` when a Claude conversation goes out as a message thread.
        let mut threaded: Option<Threaded> = None;
        let mut shortened: Option<Shortened> = None;
        let (upstream_req, endpoint) = if let Some(native) = &ctx.native {
            if let Some(body) = translated {
                if served == BackendGroup::Claude {
                    let mut body = body;
                    shape_claude_sdk_body(&mut body);
                    (
                        ProviderRequest {
                            method: Method::POST,
                            path: "/v1/messages".into(),
                            headers: HeaderMap::new(),
                            body: Bytes::from(body.to_string()),
                        },
                        "claude-agent-sdk".into(),
                    )
                } else if served == BackendGroup::Codex {
                    // The Gemini API on codex: its Messages translation takes
                    // the Messages ingress's codex arm (the Responses ingress
                    // never lands here — codex is its native backend).
                    match state
                        .codex
                        .build_request(body.to_string().as_bytes(), &credential)
                    {
                        Ok((req, client_stream)) => {
                            translate_stream = Some(client_stream);
                            (req, state.codex.endpoint().to_string())
                        }
                        Err(err) => {
                            return invalid_request_response(
                                state,
                                ctx,
                                &account,
                                &err.to_string(),
                            );
                        }
                    }
                } else if let Some(shape) = &grok_shape {
                    match state.grok.build_request_with_shape(
                        body.to_string().as_bytes(),
                        &credential,
                        shape,
                    ) {
                        Ok((req, _)) => {
                            translate_stream = Some(true);
                            (req, state.grok.endpoint().to_string())
                        }
                        Err(err) => {
                            return invalid_request_response(
                                state,
                                ctx,
                                &account,
                                &err.to_string(),
                            );
                        }
                    }
                } else if served == BackendGroup::Gemini {
                    // Responses → Messages → gemini adapter, the grok shape
                    // (docs/gemini/spec.md §R5). Explicit so a gemini
                    // credential can never fall into the openrouter arm below.
                    match state
                        .gemini
                        .build_request(body.to_string().as_bytes(), &credential)
                    {
                        Ok((req, _)) => {
                            ctx.gemini_converter = Some(gemini_converter_keys(state, &body));
                            translate_stream = Some(true);
                            (req, state.gemini.endpoint().to_string())
                        }
                        Err(ProviderError::InvalidRequest(message)) => {
                            return invalid_request_response(state, ctx, &account, &message);
                        }
                        Err(err) => {
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            return rewrite_error(state, ctx, err.to_string());
                        }
                    }
                } else {
                    // OpenRouter's Anthropic endpoint takes the translated
                    // Messages body at `/v1/messages` — never at the client's
                    // own path (`/v1/responses`, `/v1beta/models/…`) — with
                    // Messages headers instead of the client's.
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
                    let req = ProviderRequest {
                        method: Method::POST,
                        path: "/v1/messages".into(),
                        headers,
                        body: Bytes::from(body.to_string()),
                    };
                    match messages_request(&*state.openrouter, req, &credential) {
                        Ok(req) => (req, state.openrouter.endpoint().to_string()),
                        Err(err) => {
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            return rewrite_error(state, ctx, err.to_string());
                        }
                    }
                }
            } else {
                match native_request(state, native, &credential) {
                    Ok((req, endpoint, relay)) => {
                        translate_stream = relay;
                        (req, endpoint)
                    }
                    Err(err) => {
                        ctx.emit_finished(state, Some(&account), StatusCode::BAD_REQUEST, None);
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            &err.to_string(),
                        );
                    }
                }
            }
        } else if is_translate {
            let built = match served {
                BackendGroup::Codex => {
                    let request = match ctx.auto_classifier.as_ref().map(|r| (r, &r.target)) {
                        Some((route, Target::Codex(shape))) => state
                            .codex
                            .build_request_with_shape(&route.body, &credential, shape),
                        _ => state.codex.build_request(ctx.codex_body(), &credential),
                    };
                    request.map(|out| (out, state.codex.endpoint().to_string()))
                }
                BackendGroup::Grok => {
                    let request =
                        match ctx.auto_classifier.as_ref().map(|r| (r, &r.target)) {
                            Some((route, Target::Grok(shape))) => state
                                .grok
                                .build_request_with_shape(&route.body, &credential, shape),
                            _ => state.grok.build_request(&ctx.body, &credential),
                        };
                    request.map(|out| (out, state.grok.endpoint().to_string()))
                }
                // A body the adapter refuses was already a local 400 at the
                // step-2 gate (same translation), before any refresh.
                BackendGroup::Gemini => {
                    let built = state.gemini.build_request(&ctx.body, &credential);
                    if built.is_ok() {
                        let body = serde_json::from_slice::<serde_json::Value>(&ctx.body)
                            .unwrap_or(serde_json::Value::Null);
                        ctx.gemini_converter = Some(gemini_converter_keys(state, &body));
                    }
                    built.map(|out| (out, state.gemini.endpoint().to_string()))
                }
                BackendGroup::Claude | BackendGroup::OpenRouter => {
                    unreachable!("is_translate excludes claude and openrouter")
                }
            };
            match built {
                Ok(((req, client_stream), endpoint)) => {
                    translate_stream = Some(client_stream);
                    (req, endpoint)
                }
                Err(err) => {
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                    return rewrite_error(state, ctx, err.to_string());
                }
            }
        } else if served == BackendGroup::OpenRouter {
            match messages_request(&*state.openrouter, ctx.as_sent(), &credential) {
                Ok(req) => (req, state.openrouter.endpoint().to_string()),
                Err(err) => {
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                    return rewrite_error(state, ctx, err.to_string());
                }
            }
        } else {
            match messages_request(&*state.provider, ctx.as_sent(), &credential) {
                Ok(mut req) => {
                    threaded = Threaded::new(state, ctx, &account, &credential, &mut req);
                    shortened = Shortened::new(state, ctx, &mut req);
                    (req, state.provider.endpoint().to_string())
                }
                Err(err) => {
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                    return rewrite_error(state, ctx, err.to_string());
                }
            }
        };
        // Raw-io 4-payload capture (UI-8): whenever the proxy REWRITES the
        // payload the upstream request differs from the client's, so the
        // rewritten half must be kept for the raw viewer. That is true of the
        // translate path AND of openrouter — which is not a translator but
        // still swaps the `model` field, drops the anthropic-only betas, and
        // targets a different host with a different credential. Gating this on
        // `is_translate` alone would render an openrouter exchange as the
        // 2-payload byte-identity view and hide what actually went on the
        // wire, which is exactly the evidence a model-routing incident needs.
        // The anthropic passthrough stays 2-payload (its `normalize_body` is a
        // client-annotation strip, not a routing decision), except on a
        // message thread and for a shortened progress request, where most of
        // the conversation stays behind.
        let rewrites_payload = is_translate
            || served == BackendGroup::OpenRouter
            || threaded.is_some()
            || shortened.is_some();
        let keep_upstream = rewrites_payload && ctx.raw_io_path(state).is_some();
        let mut upstream_meta = keep_upstream.then(|| UpstreamMeta::of(&endpoint, &upstream_req));
        if ctx.log_enabled {
            ctx.log(format!(
                "=== REQUEST (account: {account}, switches: {switches}) ===\n{} {}{}\n{}",
                upstream_req.method,
                endpoint.trim_end_matches('/'),
                upstream_req.path,
                format_headers(&upstream_req.headers)
            ));
        }
        if ctx.native.is_some() {
            ctx.native_account = Some(account.0.clone());
            ctx.native_upstream = Some(crate::proxy::raw_io::UpstreamRaw {
                url: Some(format!(
                    "{}{}",
                    endpoint.trim_end_matches('/'),
                    upstream_req.path
                )),
                request_body: Some(crate::proxy::raw_io::bounded_body(
                    &upstream_req.body,
                    state.config.raw_io.max_body_bytes,
                )),
                request_headers: Some(redacted_header_pairs(&upstream_req.headers)),
                ..Default::default()
            });
        }
        ctx.dispatched = Some(std::time::Instant::now());
        let mut sdk_account_rejected = false;
        let send_result = if endpoint == "claude-agent-sdk" {
            match crate::provider::claude_sdk::send(
                &upstream_req.body,
                &credential,
                state.provider.endpoint(),
            )
            .await
            {
                Ok(sdk) => {
                    sdk_account_rejected = sdk.account_rejected;
                    Ok(sdk.response)
                }
                Err(detail) => {
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                    return error_response(StatusCode::BAD_GATEWAY, "proxy_error", &detail);
                }
            }
        } else if let Some(threaded) = &mut threaded {
            let sent = threaded
                .send(state, ctx, &endpoint, upstream_req, &account)
                .await;
            sent.map(|(response, req)| {
                if keep_upstream {
                    upstream_meta = Some(UpstreamMeta::of(&endpoint, &req));
                }
                response
            })
        } else if let Some(shortened) = shortened {
            let sent = shortened.send(state, ctx, &endpoint, upstream_req).await;
            sent.map(|(response, req)| {
                if keep_upstream {
                    upstream_meta = Some(UpstreamMeta::of(&endpoint, &req));
                }
                response
            })
        } else {
            let priority = ctx.priority();
            state
                .uplinks
                .send(&endpoint, &upstream_req, priority, &mut ctx.dispatched)
                .await
        };

        let mut response = match send_result {
            Ok(response) => response,
            // No answer is no verdict on the account: it stays in the pool, and
            // the client sends the request again.
            Err(err) => {
                tracing::warn!(id = ctx.activity_id, account = %account, error = %err, "transient upstream error");
                ctx.log(format!("=== ERROR ===\ntransient: {err}"));
                ctx.flush_log(state);
                state.emit(ActivityEvent::Error {
                    context: Some("upstream".into()),
                    message: format!("{NO_ANSWER} {account}: {err}"),
                });
                ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                return transient_response(&err.to_string());
            }
        };

        // Only the local lease determines which protocol arrived. Never let
        // a provider's header change metering or select the return adapter.
        response.headers_mut().remove("x-llmux-native-responses");
        if serves_native && response.status().is_success() {
            response.extensions_mut().insert(served);
            // The Codex subscription gateway can stream without a content type.
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            );
        }
        // 4. Feed rate-limit evidence to the scheduler. If this evidence
        // just pushed the CURRENT account over a threshold, re-evaluate NOW
        // (FR3: selection runs when the current account becomes ineligible,
        // not on the next 60s tick) — so the next request lands on the new
        // pick while this in-flight one finishes on its pinned lease.
        let parsed = rl_headers::parse(response.headers());
        if !parsed.is_empty() {
            let now = SystemTime::now();
            state.pool.record_headers(&account, &parsed, now);
            reevaluate_if_current_ineligible(state, &lane, &params, &account, now);
        }

        // 5. Taxonomy.
        let signal = if sdk_account_rejected {
            UpstreamSignal::Persistent
        } else {
            classify(response.status(), response.headers())
        };
        match signal {
            UpstreamSignal::Relay => {
                return match translate_stream {
                    Some(client_stream) => {
                        relay_translate(
                            state,
                            ctx,
                            lease,
                            account,
                            response,
                            client_stream,
                            served,
                            upstream_meta,
                        )
                        .await
                    }
                    None => {
                        relay(
                            state,
                            ctx,
                            lease,
                            account,
                            response,
                            upstream_meta,
                            threaded,
                        )
                        .await
                    }
                };
            }
            UpstreamSignal::RateLimited { retry_after } => {
                let headers_log = format_headers(response.headers());
                // Read ONCE: the condensed detail feeds the log/activity line,
                // the raw body feeds the gemini `details[]` parse (which the
                // condensed form drops). Same detail as `upstream_error_detail`.
                let (detail, raw_body) = match response.bytes().await {
                    Ok(body) => (condense_error_body(&body), body),
                    Err(err) => (
                        format!("<error body unreadable: {}>", error_chain(&err)),
                        Bytes::new(),
                    ),
                };
                ctx.log(format!(
                    "=== RESPONSE 429 (retry-after: {retry_after:?}) ===\n{headers_log}\n{detail}"
                ));
                // Grok free-tier exhaustion (docs/grok/spec.md §R1, C9): no
                // Retry-After header, but the body names the rolling 24h
                // window. Header wins when present (unchanged path); the
                // marker parks with an ESTIMATED probe-not-before — the true
                // reset time is unknowable from the 429.
                let retry_after = match retry_after {
                    None if served == BackendGroup::Grok && grok_free_usage_exhausted(&detail) => {
                        tracing::info!(
                            id = ctx.activity_id,
                            account = %account,
                            "grok free usage exhausted; parking ~24h (estimated rolling window)"
                        );
                        Some(GROK_FREE_USAGE_COOLDOWN)
                    }
                    // Gemini states its wait in the BODY (RetryInfo), never in
                    // a header; quota exhaustion without one parks ~1h
                    // (ESTIMATED — the real reset is the model's quota
                    // resetTime). docs/gemini/spec.md §R6.
                    None if served == BackendGroup::Gemini => {
                        let body = String::from_utf8_lossy(&raw_body);
                        let wait = gemini_retry_after(&body);
                        if wait.is_some() && gemini_stated_delay(&body).is_none() {
                            tracing::info!(
                                id = ctx.activity_id,
                                account = %account,
                                "gemini quota exhausted; parking ~1h (estimated, no retry delay)"
                            );
                        }
                        wait
                    }
                    other => other,
                };
                let retry_note = match retry_after {
                    Some(d) => format!(" · retry-after {}s", d.as_secs()),
                    None => String::new(),
                };
                state.emit(ActivityEvent::Error {
                    context: Some("upstream".into()),
                    message: format!("429 from {account}: {detail}{retry_note}"),
                });
                match retry_after {
                    Some(wait)
                        if wait <= SAME_ACCOUNT_WAIT_MAX
                            && same_account_waits < MAX_SAME_ACCOUNT_WAITS =>
                    {
                        // Short park: wait it out on the same account.
                        same_account_waits += 1;
                        drop(lease);
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    Some(wait) => {
                        // Real rate limit with explicit timing: park exactly
                        // that long, switch. Exhaustion here is a genuine "no
                        // quota" 429 → tell the client when to come back. A
                        // retry-after 429 still parks account-wide (W2), whether
                        // or not the request was Fable.
                        state.pool.record_429_classified(
                            &account,
                            Some(wait),
                            ctx.model.as_deref(),
                            SystemTime::now(),
                        );
                        drop(lease);
                        switches += 1;
                        if switches > max_switches {
                            let snapshot = state.pool.snapshot();
                            let now = SystemTime::now();
                            // The served lane's own soonest recovery (trace T1
                            // 3d), not the whole pool's.
                            let retry = select::soonest_reset_in(&snapshot, &lane, now);
                            // Honest count: these parks are upstream-mandated
                            // (retry-after present), so the 429 stands — but
                            // the message speaks for the in-scope accounts,
                            // not the whole multi-group pool.
                            let (_, eligible) = select::classify_exhaustion_in(
                                &snapshot, &params, &lane, scope, now,
                            );
                            ctx.flush_log(state);
                            ctx.emit_finished(
                                state,
                                Some(&account),
                                StatusCode::TOO_MANY_REQUESTS,
                                None,
                            );
                            return exhausted_response(retry, eligible.max(1));
                        }
                        continue;
                    }
                    None => {
                        // No retry-after = transient/scope-blind limit (not
                        // necessarily the account's whole quota). Scope-aware
                        // classification (W2): a Fable request parks ONLY the
                        // Fable scope (account keeps serving non-Fable) unless
                        // the 7d window corroborates; a non-Fable request
                        // parks account-wide as before. If EVERY account is
                        // momentarily limited, return a transient 502 so the
                        // client retries promptly — never a long "quota
                        // exhausted" park on a server-side blip.
                        let reason = state.pool.record_429_classified(
                            &account,
                            None,
                            ctx.model.as_deref(),
                            SystemTime::now(),
                        );
                        tracing::debug!(
                            account = %account,
                            model = ctx.model.as_deref().unwrap_or("<none>"),
                            ?reason,
                            "recorded scope-aware 429 cooldown"
                        );
                        drop(lease);
                        // Sweep-detect (2026-07-13T23:01Z incident): a
                        // retry-after-less 429 records a Heuristic cooldown, but
                        // `heuristic_degraded_mode_in` leases straight through it, so
                        // the pool never goes Exhausted and #83's grace-park path
                        // is unreachable for a non-Fable burst — the request just
                        // hammers every account with no sleep. Count the accounts
                        // this request could still lease (ignoring the transient
                        // heuristic cooldowns it is recording); once we have swept
                        // all of them, pace on the heuristic cooldown instead of
                        // burning the switch budget.
                        swept.insert(account.clone());
                        let sweep_snapshot = state.pool.snapshot();
                        let sweep_now = SystemTime::now();
                        // The bug is specific to an ACCOUNT-WIDE heuristic lockout:
                        // only then does `heuristic_degraded_mode_in` keep leasing
                        // through the cooldowns so the pool never exhausts. A Fable
                        // request records a MODEL-SCOPED cooldown and leaves the
                        // account-wide state eligible (mod.rs record_429_classified),
                        // so it does NOT enter heuristic-degraded mode and is handled
                        // by the #83 CooldownBlocked path above — don't hijack it.
                        // Candidate count then confirms EVERY leasable account was
                        // actually swept (an account another request already parked
                        // is still leasable in degraded mode, so must be probed too).
                        // Both checks span the request's WALK (`.prd/28` T1 3c):
                        // pass 1 serves from any lane that can serve normally, so
                        // only a walk with no such lane is locked out.
                        let sweep_lanes = walk_lanes(&sweep_snapshot, &order, group);
                        let (walk_degraded, candidates) = walk_sweep_state(
                            &sweep_snapshot,
                            &params,
                            &sweep_lanes,
                            scope,
                            sweep_now,
                        );
                        // Deliberately a CARDINALITY compare (`swept.len() >=
                        // candidates`), not a set-inclusion check that `swept`
                        // ⊇ the exact candidate ids. When the guard holds,
                        // heuristic-degraded mode is active, which by its own
                        // definition means every in-scope candidate is CURRENTLY
                        // heuristic-parked — evidence the burst is org-level, not
                        // one bad account. At that point WHO did the parking is
                        // irrelevant to the decision (this request or a sibling
                        // under the same burst); all that matters is that the
                        // whole candidate pool is transiently down. The only way
                        // cardinality and true membership disagree is if a
                        // candidate churned in/out between the per-429 snapshots
                        // (a sibling recovers/parks an account mid-sweep); the
                        // worst case is one unnecessary park (~8s) — strictly the
                        // safe side (pace, never hammer), and self-correcting on
                        // the next probe. A membership check would instead risk
                        // MISSING completion under churn and resume hammering.
                        let swept_whole_pool = walk_degraded && swept.len() >= candidates.max(1);
                        if swept_whole_pool {
                            if should_park_swept(exhaust_parked) {
                                let park = sweep_park_duration();
                                exhaust_parked += park;
                                exhaust_parks += 1;
                                // Reset the switch counter: the post-park reprobe
                                // is a fresh attempt at a (hopefully) recovered
                                // pool, not another hop in the sweep. Without this
                                // the reprobe trips `switches > max_switches` and
                                // 502s the very request we parked to rescue.
                                switches = 0;
                                tracing::info!(
                                    id = ctx.activity_id,
                                    parks = exhaust_parks,
                                    parked_ms = exhaust_parked.as_millis() as u64,
                                    candidates,
                                    "429 burst swept every in-scope account; pacing on heuristic cooldown before reprobe"
                                );
                                tokio::time::sleep(park).await;
                                // Keep `swept` intact: if the reprobe 429s again
                                // the burst is still on and we re-detect the
                                // completed sweep immediately (re-park within
                                // budget, else the 502 below).
                                continue;
                            }
                            // Budget spent: stop paying for parks and hand back the
                            // same deliberate transient 502 as the #83 cooldown
                            // path, so the client retries promptly instead of
                            // honoring a bogus quota-exhausted wait.
                            tracing::info!(
                                id = ctx.activity_id,
                                parks = exhaust_parks,
                                parked_ms = exhaust_parked.as_millis() as u64,
                                "429-burst sweep parks did not outlast the burst; answering transient 502"
                            );
                            ctx.log(
                                "=== ERROR ===\nall eligible accounts transiently rate-limited"
                                    .to_string(),
                            );
                            ctx.flush_log(state);
                            state.emit(ActivityEvent::Error {
                                context: Some("scheduler".into()),
                                message: format!(
                                    "{} eligible account(s) transiently rate-limited",
                                    candidates.max(1)
                                ),
                            });
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            return transient_response(
                                "upstream is temporarily rate-limiting (not a usage limit)",
                            );
                        }
                        switches += 1;
                        if switches > max_switches {
                            ctx.flush_log(state);
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            return transient_response(
                                "upstream is temporarily rate-limiting (not a usage limit)",
                            );
                        }
                        continue;
                    }
                }
            }
            UpstreamSignal::AuthRejected => {
                let mut auth_status = response.status();
                ctx.log("=== RESPONSE 401 ===".to_string());
                drop(response);
                // Without one forced refresh a 401 would bench the account
                // (sticky until re-login) for what a token grant fixes. Every
                // kind is listed, so a new one does not compile until it is
                // decided here. A dead refresh below replaces the cause with
                // its own, more specific one.
                let (refreshes, mut auth_cause) = match &credential {
                    AccountCredential::Oauth { .. }
                    | AccountCredential::Codex { .. }
                    | AccountCredential::Grok { .. }
                    | AccountCredential::Gemini { .. } => {
                        (true, crate::auth_cause::AuthCause::TokenRejected)
                    }
                    // A key was rejected outright: nothing to refresh.
                    AccountCredential::Apikey { .. } | AccountCredential::OpenRouter { .. } => {
                        (false, crate::auth_cause::AuthCause::KeyRejected)
                    }
                };
                if refreshes && !force_refreshed.contains(&account) {
                    force_refreshed.insert(account.clone());
                    // `Superseded` retries for the same reason `Refreshed`
                    // does: the pool now holds a credential this request has
                    // not tried yet (relogin-trace B2).
                    match refresh_credential(
                        state,
                        &account,
                        &credential,
                        lease.fingerprint(),
                        "request_401_refresh",
                    )
                    .await
                    {
                        RefreshOutcome::Refreshed(_) | RefreshOutcome::Superseded => {
                            drop(lease);
                            continue;
                        }
                        RefreshOutcome::Permanent { status, cause, .. } => {
                            auth_status = status;
                            auth_cause = cause;
                        }
                        RefreshOutcome::Failed { status } => {
                            ctx.flush_log(state);
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            drop(lease);
                            let status = status
                                .map_or_else(String::new, |s| format!(" (HTTP {})", s.as_u16()));
                            return transient_response(&format!("token refresh temporarily failed{status}; authentication retained, retry later"));
                        }
                        // The 401 says the token is dead and nothing can mint
                        // a new one until the operator configures the client.
                        // Not the account's fault: no bench, no switch (every
                        // account of the provider shares the missing client).
                        RefreshOutcome::Misconfigured { message } => {
                            state.emit(ActivityEvent::Error {
                                context: Some("refresh".into()),
                                message: format!("{account}: {message}"),
                            });
                            ctx.log(format!("=== ERROR ===\n{message}"));
                            ctx.flush_log(state);
                            ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                            drop(lease);
                            return error_response(
                                StatusCode::BAD_GATEWAY,
                                "proxy_error",
                                &message,
                            );
                        }
                    }
                }
                // Second 401, refresh failure, or apikey account: auth is
                // dead — mark and switch. Guarded, so a 401 earned by a
                // credential a re-login retired cannot bench its successor
                // (relogin-trace B1).
                state.record_auth_failure(
                    &account,
                    lease.fingerprint(),
                    Some(auth_status),
                    "request authentication rejected after refresh attempt",
                    auth_cause,
                );
                drop(lease);
                switches += 1;
                if switches > max_switches {
                    ctx.flush_log(state);
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        "proxy_error",
                        "all accounts rejected authentication",
                    );
                }
                continue;
            }
            UpstreamSignal::Transient => {
                let status = response.status();
                let headers_log = format_headers(response.headers());
                let detail = upstream_error_detail(response).await;
                tracing::warn!(id = ctx.activity_id, account = %account, %status, "upstream 5xx; closing client connection");
                ctx.log(format!(
                    "=== RESPONSE {status} (transient) ===\n{headers_log}\n{detail}"
                ));
                state.emit(ActivityEvent::Error {
                    context: Some("upstream".into()),
                    message: format!("{} from {account}: {detail}", status.as_u16()),
                });
                ctx.flush_log(state);
                ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                return transient_response(&format!("upstream returned {status}"));
            }
            UpstreamSignal::Persistent => {
                let status = response.status();
                let detail = upstream_error_detail(response).await;
                tracing::warn!(id = ctx.activity_id, account = %account, %status, "SDK account rejected; switching");
                ctx.log(format!(
                    "=== RESPONSE {status} (account rejected) ===\n{detail}"
                ));
                state.emit(ActivityEvent::Error {
                    context: Some("upstream".into()),
                    message: format!("{status} from {account}: {detail}; switching account"),
                });
                state.record_auth_failure(
                    &account,
                    lease.fingerprint(),
                    Some(status),
                    "persistent provider account rejection",
                    crate::auth_cause::AuthCause::AccountRejected,
                );
                drop(lease);
                switches += 1;
                if switches > max_switches {
                    ctx.flush_log(state);
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        "proxy_error",
                        "persistent upstream errors on every account",
                    );
                }
                continue;
            }
        }
    }
}

/// Re-run selection immediately when fresh evidence shows the CURRENT
/// account of the request's served `lane` is no longer eligible (threshold
/// crossed, window data updated). In-flight leases stay pinned; only the
/// lane's `current` moves. A committed switch of a `shared` lane emits
/// `AccountSwitched`; a pool lane's is logged, as on the evaluation tick (the
/// feed's switch row describes the global current).
fn reevaluate_if_current_ineligible(
    state: &AppState,
    lane: &Lane,
    params: &select::SelectParams,
    account: &AccountId,
    now: SystemTime,
) {
    let non_fable = select::RequestScope::NonFable;
    let snapshot = state.pool.snapshot();
    if snapshot.current_in(lane, non_fable) != Some(account) {
        return;
    }
    let Some(target) = snapshot.accounts.iter().find(|a| &a.id == account) else {
        return;
    };
    let headers_only = select::headers_only_mode_in(&snapshot, params, lane, now);
    let Some(reason) = select::eligibility(target, params, now, headers_only) else {
        return; // still eligible — session stickiness holds
    };
    let before = snapshot.current_in(lane, non_fable).cloned();
    if let Decision::Switch { to } = state.pool.evaluate_in(lane, params, now, non_fable) {
        tracing::info!(from = %account, to = %to, pool = %lane.pool, ?reason, "current account became ineligible; switched");
        if lane.pool.is_shared() {
            state.emit(ActivityEvent::AccountSwitched {
                from: before.map(|id| id.0),
                to: to.0,
                reason: Some(format!("{reason:?}")),
            });
        }
    }
}

/// Why a lane, or a whole walk, could not lease, for the client-facing
/// failure mode (issue #71): a transient cooldown park must never be answered
/// with a window-reset-scale `retry-after`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ExhaustInfo {
    retry_after: Option<Duration>,
    kind: select::ExhaustionKind,
    eligible: usize,
}

/// The lanes of a request's walk (`.prd/28` trace T1 3c): one per pool of
/// `order`, in order, keeping only the lanes with at least one member of
/// `group` (any group under `None`). A walk with no member anywhere keeps
/// the `shared` lane alone, so an empty pool answers exactly as before (a
/// routed group no lane has is already a 404 in [`resolve_group`]).
fn walk_lanes(snapshot: &PoolSnapshot, order: &[PoolId], group: Option<BackendGroup>) -> Vec<Lane> {
    let lanes: Vec<Lane> = order
        .iter()
        .map(|pool| Lane::new(group, pool.clone()))
        .filter(|lane| snapshot.accounts.iter().any(|a| select::in_lane(a, lane)))
        .collect();
    if lanes.is_empty() {
        vec![Lane::shared(group)]
    } else {
        lanes
    }
}

/// The request loop's routing invariant (`.prd/28` trace T1 3d): the lease
/// comes from a lane of THIS request's walk, the leased account was a member
/// of that lane's pool when it was leased (`account_pool`, recorded under
/// the lease's lock), and when a group filter is active the leased
/// credential belongs to that group. `Some` names the violation — a routing
/// bug, answered 500 and never served. Pure.
fn lease_mismatch(
    account: &AccountId,
    lane: &Lane,
    account_pool: &PoolId,
    leased_group: BackendGroup,
    group: Option<BackendGroup>,
    order: &[PoolId],
) -> Option<String> {
    let lane_name = || {
        format!(
            "{}/{}",
            lane.group.map(|g| g.as_str()).unwrap_or("legacy"),
            lane.pool
        )
    };
    if lane.group != group || !order.contains(&lane.pool) {
        return Some(format!(
            "{account} was leased from lane {} outside the request's walk",
            lane_name()
        ));
    }
    if account_pool != &lane.pool {
        return Some(format!(
            "{account} is in pool {account_pool} but was leased from lane {}",
            lane_name()
        ));
    }
    group
        .filter(|group| *group != leased_group)
        .map(|group| format!("{account} is {leased_group} but request routed to {group}"))
}

/// Lease for one attempt of a request walking `order` (`.prd/28` trace T1
/// 3c). Pass 1 takes the walk's lanes in order, skipping a lane that is
/// heuristic-degraded (its usable members are all parked by retry-after-less
/// 429s); `Exhausted` moves on to the next lane. Only when pass 1 served
/// nothing does pass 2 let a heuristic-degraded lane serve through the
/// degraded path: the first one with a candidate this request has not yet
/// 429-swept (`swept`), else the first one — so a burst across lanes probes
/// every lane's candidates once and the sweep paces, as it does in one lane.
/// When every lane failed, `Err` is the walk's ONE combined answer
/// ([`combine_exhaustion`]). `holders` never changes which lane serves, only
/// the account inside it: a key's own pool still comes first.
fn acquire_walk(
    state: &AppState,
    order: &[PoolId],
    group: Option<BackendGroup>,
    params: &select::SelectParams,
    scope: select::RequestScope,
    swept: &HashSet<AccountId>,
    holders: &[AccountId],
) -> Result<crate::scheduler::AccountLease, ExhaustInfo> {
    /// The order a lane is tried in: serves normally, then degraded with an
    /// unswept candidate, then degraded.
    const NORMAL: u8 = 0;
    const UNSWEPT: u8 = 1;
    const SWEPT: u8 = 2;
    let lanes: Vec<(Lane, u8)> = {
        let snapshot = state.pool.snapshot();
        let now = SystemTime::now();
        walk_lanes(&snapshot, order, group)
            .into_iter()
            .map(|lane| {
                let rank = if !select::heuristic_degraded_mode_in(&snapshot, params, &lane, now) {
                    NORMAL
                } else if has_unswept_candidate(&snapshot, params, &lane, scope, now, swept) {
                    UNSWEPT
                } else {
                    SWEPT
                };
                (lane, rank)
            })
            .collect()
    };
    // Each walked lane contributes exactly one answer: from pass 1, or from
    // pass 2 when pass 1 skipped it.
    let mut failed = Vec::with_capacity(lanes.len());
    for pass in [NORMAL, UNSWEPT, SWEPT] {
        for (lane, _) in lanes.iter().filter(|(_, rank)| *rank == pass) {
            match acquire_lease_in(state, lane, params, scope, swept, holders) {
                Ok(lease) => return Ok(lease),
                Err(info) => failed.push(info),
            }
        }
    }
    Err(combine_exhaustion(&failed))
}

/// Whether `lane` has a candidate the degraded path could lease (the filter
/// of `degraded_candidate_count_in`) that is not in `swept`.
fn has_unswept_candidate(
    snapshot: &PoolSnapshot,
    params: &select::SelectParams,
    lane: &Lane,
    scope: select::RequestScope,
    now: SystemTime,
    swept: &HashSet<AccountId>,
) -> bool {
    let headers_only = select::headers_only_mode_in(snapshot, params, lane, now);
    snapshot.accounts.iter().any(|account| {
        select::in_lane(account, lane)
            && !swept.contains(&account.id)
            && select::gate_scoped(account, params, now, headers_only, true, scope).is_none()
    })
}

/// The one answer of a walk whose every lane failed (`.prd/28` trace T1 3c).
/// `eligible` is the sum over the lanes.
///
/// - Any lane cooldown-blocked → `CooldownBlocked` with the soonest park as
///   `min_expiry`, and `upstream_mandated` of THAT park; on a tie the
///   mandated park wins, so the answer never depends on the lane order.
///   - Not mandated (the grace park / 502 path): `retry_after` is that park.
///   - Mandated (the 429 path): `retry_after` is the soonest honest wait over
///     EVERY walked lane — mandated parks and window-blocked lanes' resets
///     alike — since the client may come back as soon as any lane recovers.
///     A non-mandated park is never sooner here (it would have won).
/// - Otherwise `WindowBlocked` with the soonest of the lanes' own window
///   answers.
///
/// With one lane this is that lane's answer unchanged. Pure.
fn combine_exhaustion(lanes: &[ExhaustInfo]) -> ExhaustInfo {
    let eligible = lanes.iter().map(|info| info.eligible).sum();
    let soonest_wait = lanes.iter().filter_map(|info| info.retry_after).min();
    let soonest_park = lanes
        .iter()
        .filter_map(|info| match info.kind {
            select::ExhaustionKind::CooldownBlocked {
                min_expiry,
                upstream_mandated,
            } => Some((min_expiry, upstream_mandated)),
            select::ExhaustionKind::WindowBlocked => None,
        })
        .min_by_key(|(min_expiry, upstream_mandated)| (*min_expiry, !*upstream_mandated));
    match soonest_park {
        Some((min_expiry, upstream_mandated)) => ExhaustInfo {
            retry_after: if upstream_mandated {
                soonest_wait
            } else {
                Some(min_expiry)
            },
            kind: select::ExhaustionKind::CooldownBlocked {
                min_expiry,
                upstream_mandated,
            },
            eligible,
        },
        None => ExhaustInfo {
            retry_after: soonest_wait,
            kind: select::ExhaustionKind::WindowBlocked,
            eligible,
        },
    }
}

/// Walk-wide state for the retry-after-less 429 sweep (2026-07-13 incident)
/// over a request's `lanes` (`.prd/28` trace T1 3c): whether the walk is
/// locked out by heuristic parks — at least one lane is heuristic-degraded
/// and no other lane can serve normally (pass 1 would take that one; a lane
/// with no leasable candidate at all neither arms nor vetoes the lockout) —
/// and how many accounts the request could still lease through those parks,
/// the union of the lanes' candidates (lanes are disjoint). With one lane
/// this is exactly `heuristic_degraded_mode_in` and
/// `degraded_candidate_count_in`. Pure.
fn walk_sweep_state(
    snapshot: &PoolSnapshot,
    params: &select::SelectParams,
    lanes: &[Lane],
    scope: select::RequestScope,
    now: SystemTime,
) -> (bool, usize) {
    let mut degraded = false;
    let mut serves_normally = false;
    let mut candidates = 0usize;
    for lane in lanes {
        let lane_candidates =
            select::degraded_candidate_count_in(snapshot, params, lane, scope, now);
        candidates += lane_candidates;
        if select::heuristic_degraded_mode_in(snapshot, params, lane, now) {
            degraded = true;
        } else if lane_candidates > 0 {
            serves_normally = true;
        }
    }
    (degraded && !serves_normally, candidates)
}

/// Lease the account of `holders` (those holding the request's reasoning, best
/// first) that can serve in `lane` ([`select::kept_account`]) and has not
/// 429'd this request (`swept`), else the current account of `lane`; when that
/// fails, run one selection pass in the lane and try once more. A
/// heuristic-degraded lane's selection prefers an unswept candidate too
/// ([`select::pick_in_avoiding`]), so a lane the walk ranked for its unswept
/// candidate yields one. `Err` carries why the lane is exhausted plus the
/// honest recovery hint ([`lane_exhaustion`]).
fn acquire_lease_in(
    state: &AppState,
    lane: &Lane,
    params: &select::SelectParams,
    scope: select::RequestScope,
    swept: &HashSet<AccountId>,
    holders: &[AccountId],
) -> Result<crate::scheduler::AccountLease, ExhaustInfo> {
    let untried: Vec<AccountId> = holders
        .iter()
        .filter(|holder| !swept.contains(holder))
        .cloned()
        .collect();
    if let Some(lease) = state.pool.lease_kept(lane, &untried, params, scope) {
        return Ok(lease);
    }
    let now = SystemTime::now();
    // Heuristic-degraded selection MUST go through `pick`, not the sticky
    // fast-path. `lease_in` deliberately ignores the 7d ceiling for the
    // sticky current; in degraded mode it also drops the Heuristic cooldown
    // gate, so the sticky current could be re-leased even when it is over its
    // real quota (7d) — bypassing the ceiling `pick` enforces — and the
    // soonest-freed ranking would never run. Routing through `evaluate`/`pick`
    // gates quota AND picks the soonest-freed, fully-gated account.
    let degraded = {
        let snapshot = state.pool.snapshot();
        select::heuristic_degraded_mode_in(&snapshot, params, lane, now)
    };
    if !degraded {
        // Scope-aware lease: a Fable request refuses a Fable-dead sticky current
        // (Fable cooldown / preemptive exclusion) and falls through to a
        // scope-aware selection pass below; non-Fable is the sticky fast-path.
        if let Ok(lease) = state.pool.lease_in(lane, params, scope) {
            return Ok(lease);
        }
    }
    match state
        .pool
        .evaluate_in_avoiding(lane, params, now, scope, swept)
    {
        // `Decision::Exhausted` predates the reason split; classify on a
        // fresh snapshot so a cooldown park answers with its own expiry.
        Decision::Exhausted { .. } => Err(lane_exhaustion(state, lane, params, scope)),
        Decision::Stay | Decision::Switch { .. } => state
            .pool
            .lease_in(lane, params, scope)
            .map_err(|_| lane_exhaustion(state, lane, params, scope)),
    }
}

/// Why `lane` cannot lease, on a fresh snapshot: a cooldown park answers
/// with its own expiry, real exhaustion with the lane's OWN soonest recovery
/// (`soonest_reset_in`, not the whole pool's), capped at the save cutoff.
fn lane_exhaustion(
    state: &AppState,
    lane: &Lane,
    params: &select::SelectParams,
    scope: select::RequestScope,
) -> ExhaustInfo {
    let snapshot = state.pool.snapshot();
    let now = SystemTime::now();
    let (kind, eligible) = select::classify_exhaustion_in(&snapshot, params, lane, scope, now);
    let retry_after = match kind {
        select::ExhaustionKind::CooldownBlocked { min_expiry, .. } => Some(min_expiry),
        select::ExhaustionKind::WindowBlocked => {
            select::cap_at_save_cutoff(select::soonest_reset_in(&snapshot, lane, now), params, now)
        }
    };
    ExhaustInfo {
        retry_after,
        kind,
        eligible,
    }
}

/// Resolve the effective routing group for a request, applying the
/// `on_empty_group` policy. Returns:
/// - `Ok(None)` — routing disabled (legacy single-slot path).
/// - `Ok(Some(group))` — routing on; the model's group has ≥1 account in a
///   pool of `order` (or `on_empty_group="fallback"` redirected to a group
///   that does).
/// - `Err(response)` — `on_empty_group="error"` and no pool of `order` has an
///   account of the matched group: a clean Anthropic-shaped 404
///   not_found_error. The other group's accounts are left untouched.
fn resolve_group(
    state: &AppState,
    ctx: &ForwardContext,
    snapshot: &PoolSnapshot,
    order: &[PoolId],
) -> Result<Option<BackendGroup>, Box<Response>> {
    let Some(group) = ctx.group else {
        return Ok(None); // routing disabled
    };
    // Members are counted over the request's walk only (`.prd/28` trace T1
    // 3c): another key's dedicated subscription is not this request's.
    let has_account = |g: BackendGroup| {
        snapshot
            .accounts
            .iter()
            .any(|a| a.group == g && order.contains(&a.pool))
    };
    if has_account(group) {
        return Ok(Some(group));
    }
    // Matched group is empty — apply the policy.
    let model = ctx.model.as_deref().unwrap_or("<none>");
    if ctx.auto_classifier.is_none()
        && state
            .config
            .routing
            .on_empty_group
            .eq_ignore_ascii_case("fallback")
    {
        // Fixed fallback scan order Claude → Codex → Grok (spec §R5, C2b):
        // the first OTHER group with ≥1 configured account serves the
        // request under its own provider semantics.
        for &other in BackendGroup::ALL {
            if other == group {
                continue;
            }
            if has_account(other) {
                tracing::info!(
                    model, from = %group, to = %other,
                    "routing: matched group empty; on_empty_group=fallback → other group"
                );
                return Ok(Some(other));
            }
        }
        // No group has an account — fall through to the 404.
    }
    let message = format!("no {group} account configured for model {model}");
    tracing::warn!(model, %group, "routing: {message}");
    Err(Box::new(not_found_response(&message)))
}

/// Expiry of a refreshable (oauth-style) credential: anthropic `Oauth`,
/// `Codex`, `Grok` and `Gemini` all rotate access tokens. `Apikey` never
/// expires, and neither does `OpenRouter` — its PKCE exchange yields a
/// long-lived API key rather than an access/refresh pair
/// (docs/openrouter/spec.md §R1).
pub(super) fn refreshable_expiry(credential: &AccountCredential) -> Option<u64> {
    match credential {
        AccountCredential::Oauth { expires_at_ms, .. }
        | AccountCredential::Codex { expires_at_ms, .. }
        | AccountCredential::Grok { expires_at_ms, .. }
        | AccountCredential::Gemini { expires_at_ms, .. } => Some(*expires_at_ms),
        AccountCredential::Apikey { .. } | AccountCredential::OpenRouter { .. } => None,
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(super) fn expiring_soon(expires_at_ms: u64) -> bool {
    expires_at_ms <= now_epoch_ms().saturating_add(REFRESH_AHEAD_MS)
}

#[derive(Clone)]
pub(crate) enum RefreshOutcome {
    /// New tokens are live in the pool (and persisted); use this credential.
    Refreshed(AccountCredential),
    /// Refresh token is dead (401/invalid_grant) — re-login required.
    /// `detail` is the upstream reason rendered by [`refresh_death_detail`]:
    /// without it the operator-visible message said only "refresh token dead",
    /// which hid the one distinction that matters — expired (just re-login)
    /// vs. rotated-out-from-under-us by a second daemon (shared host, 2026-09-10..21).
    Permanent {
        detail: String,
        status: StatusCode,
        /// The classified reason (expired / rotated / revoked / …) the
        /// account is benched under — what every status surface shows.
        cause: crate::auth_cause::AuthCause,
    },
    /// Transient refresh failure — old token may still work.
    Failed { status: Option<StatusCode> },
    /// No refresh was attempted: the provider's OAuth client is not
    /// configured (gemini: `GeminiConfig::oauth_client`). A CONFIGURATION
    /// failure shared by every account of the provider — never a verdict on
    /// this account's refresh token, so it never benches the account or asks
    /// for a re-login. `message` is the operator-facing fix.
    Misconfigured { message: String },
    /// The pool holds another credential for the account by now: a re-login
    /// landed while this refresh was in flight and its tokens were discarded
    /// (`docs/keys-history/relogin-trace.md` B2), or the credential was
    /// retired before the refresh began and nothing was sent. Nothing was
    /// written to the pool or the config file; the caller must fall back to
    /// whatever the pool holds now, and must NOT treat this as an auth failure.
    Superseded,
}

/// Longest reason we quote in a refresh-death detail — enough to recognise an
/// HTML error page or a provider incident string, short enough to stay one
/// line in the TUI log. Applied to EVERY branch (structured fields included):
/// a provider's `error_description` is as unparsed, from our point of view,
/// as an HTML page.
const RAW_DETAIL_LIMIT: usize = 120;

/// Appended when the upstream reason says the refresh token is unknown rather
/// than merely expired: that is the signature of a SECOND process rotating the
/// same refresh-token family, not of a stale login.
const ROTATED_HINT: &str =
    " — token was rotated elsewhere (another llmux daemon or a copied config using this login?)";

/// Appended when the upstream says "revoked": most often the same rotation
/// story (grok phrases a superseded token this way), but a user revoking the
/// grant in the provider's account settings produces the identical sentence,
/// so the hint names both.
const REVOKED_HINT: &str =
    " — token was rotated elsewhere (another llmux daemon or a copied config?) or the grant was revoked upstream";

/// Render the upstream reason a refresh died, for the operator-facing message.
///
/// WHY this exists: the message used to be "refresh token dead; re-login
/// required" and nothing else, which hid the only distinction that changes what
/// the operator should DO. On a shared host (2026-09-10..21) a retired daemon kept
/// draining for 25 days and its background refresh loop kept rotating the same
/// OAuth refresh-token family as its successor; the loser saw `invalid_grant
/// "Refresh token not found or invalid"` and benched a perfectly good account.
/// Re-logging in would have been undone by the next tick — the actual fix was
/// killing the zombie daemon.
///
/// Both anthropic and grok answer `{"error": ..., "error_description": ...}`,
/// so the preference order is `error_description` (the actionable sentence),
/// then `error`, then the raw body. Whichever branch wins, the text is
/// upstream-authored and lands in the activity log and the TUI, so every
/// branch goes through the same sanitizer: credentials masked, whitespace
/// collapsed to one line, length bounded. A structured field is not trusted
/// more than an HTML page just because it parsed.
pub(crate) fn refresh_death_detail(status: &StatusCode, body: &str) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let field = |name: &str| {
        parsed
            .as_ref()
            .and_then(|doc| doc.get(name))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let reason = match (field("error"), field("error_description")) {
        (Some(error), Some(description)) => format!("{error}: {description}"),
        (Some(error), None) => error,
        (None, Some(description)) => description,
        (None, None) => body.to_string(),
    };
    let reason = sanitize_detail(&reason);
    // An empty/whitespace body would otherwise render as a dangling status.
    let reason = if reason.is_empty() {
        "no upstream detail".to_string()
    } else {
        reason
    };
    let hint = {
        let lower = reason.to_lowercase();
        if lower.contains("not found or invalid") {
            ROTATED_HINT
        } else if lower.contains("revoked") {
            REVOKED_HINT
        } else {
            ""
        }
    };
    format!("{} {reason}{hint}", status.as_u16())
}

/// The one sanitizer every refresh-death reason passes through, structured
/// or raw: mask credential-shaped tokens, collapse to one line, bound length.
pub(super) fn sanitize_detail(text: &str) -> String {
    collapse_and_truncate(&super::logging::mask_credentials(text), RAW_DETAIL_LIMIT)
}

/// One-line rendering of an arbitrary payload: runs of whitespace (a pretty
/// -printed JSON body, an HTML page) become single spaces, then cut to `limit`
/// CHARACTERS — never bytes, so a multi-byte body cannot panic the slice.
fn collapse_and_truncate(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match collapsed.char_indices().nth(limit) {
        Some((cut, _)) => format!("{}…", &collapsed[..cut]),
        None => collapsed,
    }
}

/// Refresh an oauth credential: token grant, pool update, and the new tokens
/// in the config file. All of it is one job of the daemon
/// ([`super::refresh::RefreshCoalescer`]): callers with the same refresh token
/// share it, and it runs to its end when they hang up. `pub(crate)` because
/// the server's background refresh task uses this exact path, so request-time
/// and background refreshes share a job too.
///
/// `expected` is the fingerprint `credential` was captured WITH (a lease's
/// pinned fingerprint, or one `credential_with_fingerprint` returned in the
/// same lock). A caller whose credential is not the account's any more gets
/// [`RefreshOutcome::Superseded`], and the tokens of a refresh that a re-login
/// overtook are written nowhere (`docs/keys-history/relogin-trace.md` B2/B3).
pub(crate) async fn refresh_credential(
    state: &AppState,
    account: &AccountId,
    credential: &AccountCredential,
    expected: &AccountFingerprint,
    source: &'static str,
) -> RefreshOutcome {
    let Some(spent) = credential.refresh_token() else {
        return RefreshOutcome::Failed { status: None };
    };
    let start = || {
        let (state, account) = (state.clone(), account.clone());
        let (credential, expected) = (credential.clone(), expected.clone());
        async move { refresh_now(&state, &account, &credential, &expected, source).await }
    };
    let outcome = state.refresher.run(account, spent, expected, start).await;
    // The owner may have signed in again while this caller waited, or within
    // the minute a failure is kept. The outcome is the old login's then.
    let held = state.pool.credential_with_fingerprint(account);
    let overtaken = match &outcome {
        RefreshOutcome::Refreshed(fresh) => held.is_none_or(|(held, _)| held != *fresh),
        RefreshOutcome::Permanent { .. } | RefreshOutcome::Failed { .. } => {
            held.is_none_or(|(_, held)| held != *expected)
        }
        RefreshOutcome::Misconfigured { .. } | RefreshOutcome::Superseded => false,
    };
    if overtaken {
        return RefreshOutcome::Superseded;
    }
    outcome
}

/// The job of [`refresh_credential`].
async fn refresh_now(
    state: &AppState,
    account: &AccountId,
    credential: &AccountCredential,
    expected: &AccountFingerprint,
    source: &'static str,
) -> RefreshOutcome {
    // The caller held on to a credential that was refreshed or replaced in the
    // meantime. Its refresh token is spent: sending it again gets the login
    // revoked at a provider that watches for reuse.
    if state.pool.fingerprint(account).as_ref() != Some(expected) {
        return RefreshOutcome::Superseded;
    }
    let has_spent_token =
        |held: &AccountCredential| held.refresh_token() == credential.refresh_token();
    state
        .hub
        .account_history
        .record(crate::account_history::AccountEvent::new(
            &account.0,
            source,
            "started",
            None,
            "OAuth token refresh requested",
            "auth unchanged",
            SystemTime::now(),
        ));
    let outcome = match credential {
        AccountCredential::Oauth { refresh_token, .. } => {
            let token_url = state.refresher.token_url();
            crate::auth::oauth::refresh_at(&state.client, token_url, refresh_token).await
        }
        AccountCredential::Codex { refresh_token, .. } => {
            crate::auth::codex::refresh_codex_at(
                &state.client,
                &state.config.codex.token_url,
                refresh_token,
            )
            .await
        }
        AccountCredential::Grok {
            refresh_token,
            token_endpoint,
            ..
        } => {
            // Grok refreshes hit the token endpoint persisted at login
            // (OIDC-discovered; re-discovered inside when blank).
            crate::auth::grok::refresh_grok_at(&state.client, token_endpoint, refresh_token).await
        }
        // Nothing to refresh: an anthropic API key and an OpenRouter key are
        // both long-lived secrets, not rotating tokens.
        AccountCredential::Apikey { .. } | AccountCredential::OpenRouter { .. } => {
            return RefreshOutcome::Failed { status: None }
        }
        // Google `refresh_token` grant against the configured token URL
        // (docs/gemini/spec.md §R2).
        // Without the operator-configured OAuth client there is no grant to
        // send: no IO, and a configuration verdict instead of a token one.
        AccountCredential::Gemini { refresh_token, .. } => match state.gemini_oauth_client() {
            Ok(oauth) => {
                crate::auth::gemini::refresh_gemini(
                    &state.client,
                    oauth,
                    &state.config.gemini.token_url,
                    refresh_token,
                )
                .await
            }
            Err(err) => {
                tracing::warn!(account = %account, error = %err, "token refresh not attempted");
                return RefreshOutcome::Misconfigured {
                    message: err.to_string(),
                };
            }
        },
    };
    match outcome {
        Ok(tokens) => {
            let spent = credential.refresh_token().map(str::to_string);
            let installed = install_tokens(state, account, spent, tokens.clone()).await;
            let Some((fresh, saved)) = installed else {
                tracing::info!(
                    account = %account,
                    "token refresh superseded by a newer credential; discarded"
                );
                state
                    .hub
                    .account_history
                    .record(crate::account_history::AccountEvent::new(
                        &account.0,
                        source,
                        "discarded",
                        Some(200),
                        "refresh finished for retired credentials",
                        "current login unchanged",
                        SystemTime::now(),
                    ));
                return RefreshOutcome::Superseded;
            };
            state
                .hub
                .account_history
                .record(crate::account_history::AccountEvent::new(
                    &account.0,
                    source,
                    "success",
                    Some(200),
                    "new access token installed",
                    "auth healthy",
                    SystemTime::now(),
                ));
            state.emit(ActivityEvent::TokenRefreshed {
                account: account.0.clone(),
                expires_at_ms: tokens.expires_at_ms,
            });
            record_saved_tokens(state, account, saved);
            RefreshOutcome::Refreshed(fresh)
        }
        Err(crate::auth::AuthError::RefreshPermanent { status, body }) => {
            let reason = crate::account_history::oauth_reason(&body);
            let current = state
                .pool
                .credential(account)
                .is_some_and(|held| has_spent_token(&held));
            state
                .hub
                .account_history
                .record(crate::account_history::AccountEvent::new(
                    &account.0,
                    source,
                    if current {
                        "permanent_failure"
                    } else {
                        "discarded"
                    },
                    Some(status.as_u16()),
                    reason,
                    if current {
                        "refresh grant rejected; re-login required"
                    } else {
                        "retired credential; current login unchanged"
                    },
                    SystemTime::now(),
                ));
            tracing::warn!(account = %account, %status, reason, "refresh token rejected");
            RefreshOutcome::Permanent {
                status,
                cause: crate::auth_cause::AuthCause::from_refresh_rejection(&body),
                detail: refresh_death_detail(&status, &body),
            }
        }
        Err(err) => {
            let reason = match &err {
                crate::auth::AuthError::TokenEndpoint { body, .. } => {
                    crate::account_history::oauth_reason(body)
                }
                crate::auth::AuthError::Parse(_) => "token response could not be parsed",
                _ => "token refresh network/transport failure",
            };
            state
                .hub
                .account_history
                .record(crate::account_history::AccountEvent::new(
                    &account.0,
                    source,
                    "transient_failure",
                    err.http_status().map(|s| s.as_u16()),
                    reason,
                    "auth unchanged; retry allowed",
                    SystemTime::now(),
                ));
            tracing::warn!(account = %account, reason, "token refresh failed (transient)");
            RefreshOutcome::Failed {
                status: err.http_status(),
            }
        }
    }
}

/// What became of refreshed tokens in the config file: saved, or refused
/// because the stored account has another refresh token. `None`: persistence
/// is off.
type SavedTokens = Option<Result<bool, crate::config::ConfigError>>;

/// Give the tokens of a refresh to their account, in the pool and in the
/// config file. Both under the config write lock, like every other change of
/// the two: a reload in between would put the spent token back into the pool,
/// and the next refresh could reach the file before this one.
///
/// The tokens belong to the account as it is NOW, as long as it still has the
/// refresh token that was `spent`; it may have changed otherwise while the
/// grant ran (its project was found, the file was reloaded). Another token
/// belongs to a re-login, which owns the account (`docs/keys-history/
/// relogin-trace.md` B2/B3): then nothing is written, and the answer is `None`.
async fn install_tokens(
    state: &AppState,
    account: &AccountId,
    spent: Option<String>,
    tokens: crate::auth::oauth::OAuthTokens,
) -> Option<(AccountCredential, SavedTokens)> {
    let (pool, path) = (state.pool.clone(), state.config_path.clone());
    let id = account.clone();
    let installed = tokio::task::spawn_blocking(move || {
        let _config_write = crate::config::write_lock();
        // One timestamp, so pool and file agree on "refreshed N ago".
        let refreshed_at_ms = now_epoch_ms();
        let refresh_token = tokens.refresh_token.as_deref();
        let fresh = loop {
            let (mut fresh, held) = pool.credential_with_fingerprint(&id)?;
            if fresh.refresh_token() != spent.as_deref() {
                return None;
            }
            fresh.renew(
                &tokens.access_token,
                refresh_token,
                tokens.expires_at_ms,
                refreshed_at_ms,
                tokens.login_expires_at_ms,
            );
            if pool.update_credential_if(&id, &held, fresh.clone()) {
                break fresh;
            }
        };
        let saved = path.map(|path| {
            let ident = fresh.account_uuid().unwrap_or(&id.0);
            let mut saved = false;
            crate::config::update_path(&path, |config| {
                saved = config.update_oauth_tokens_if(
                    ident,
                    |stored| stored.refresh_token() == spent.as_deref(),
                    &tokens.access_token,
                    refresh_token,
                    tokens.expires_at_ms,
                    refreshed_at_ms,
                    tokens.login_expires_at_ms,
                );
            })
            .map(|_| saved)
        });
        Some((fresh, saved))
    })
    .await;
    installed.unwrap_or_else(|err| {
        tracing::warn!(account = %account, error = %err, "installing refreshed tokens failed");
        None
    })
}

/// Note what became of the tokens in the config file. A failed write is never
/// fatal: the pool has the live tokens.
fn record_saved_tokens(state: &AppState, account: &AccountId, saved: SavedTokens) {
    let Some(saved) = saved else { return };
    let (outcome, reason) = match &saved {
        Ok(true) => ("success", "rotated credentials saved atomically"),
        Ok(false) => (
            "discarded",
            "stored credential changed; old refresh not saved",
        ),
        Err(_) => (
            "failed",
            "credential persistence failed; restart may lose rotated token",
        ),
    };
    state
        .hub
        .account_history
        .record(crate::account_history::AccountEvent::new(
            &account.0,
            "token_persistence",
            outcome,
            None,
            reason,
            "runtime credential unchanged",
            SystemTime::now(),
        ));
    match saved {
        Ok(true) => {}
        Ok(false) => tracing::info!(
            "refreshed tokens not persisted: the stored credential moved on (re-login)"
        ),
        Err(err) => tracing::warn!(error = %err, "failed to persist refreshed tokens"),
    }
}

/// A request for a backend that takes Messages as they are: what the backend
/// cannot take is changed, and the client's credential replaced.
fn messages_request(
    provider: &impl Provider,
    mut req: ProviderRequest,
    credential: &AccountCredential,
) -> Result<ProviderRequest, ProviderError> {
    provider.prepare(&mut req);
    strip_hop_by_hop(&mut req.headers);
    provider.auth(&mut req, credential)?;
    Ok(req)
}

/// How long a refusal of a thread may take to arrive. They are a few hundred
/// bytes, and the client's own request waits for this.
const REFUSAL_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A Claude request that goes out on a message thread ([`threads`]).
struct Threaded {
    known: Arc<threads::Threads>,
    turn: threads::Turn,
    plan: threads::Plan,
    /// The request as it would go out without a thread.
    whole: ProviderRequest,
}

impl Threaded {
    /// Put `req` on a thread when it can go on one. `None` leaves it as it is.
    fn new(
        state: &AppState,
        ctx: &ForwardContext,
        account: &AccountId,
        credential: &AccountCredential,
        req: &mut ProviderRequest,
    ) -> Option<Self> {
        let path = ctx.path_query.split('?').next();
        let wanted = threads::wanted(
            state.config.proxy.claude_threads,
            credential,
            state.provider.endpoint(),
        );
        if !wanted || path != Some("/v1/messages") {
            return None;
        }
        let turn = threads::Turn::read(
            &req.body,
            &req.headers,
            ctx.kind.as_deref(),
            ctx.tenant.as_deref(),
        )?;
        let known = Arc::clone(&state.threads);
        let plan = known.plan(&turn, account, std::time::Instant::now());
        let planned = Self {
            known,
            turn,
            plan,
            whole: req.clone(),
        };
        *req = planned.request();
        Some(planned)
    }

    /// The request for the current [`Self::plan`].
    fn request(&self) -> ProviderRequest {
        let mut req = self.whole.clone();
        if let Some(body) = self.turn.body(&self.plan, &self.whole.body) {
            req.body = body;
            threads::add_beta(&mut req.headers);
        }
        req
    }

    /// Send, and send again when the API refuses the thread, at the latest with
    /// the client's own request ([`threads::after_refusal`]): three requests at
    /// most. The refusal comes before the model runs, so all it costs is a
    /// round trip. Returns the answer and the request that got it.
    async fn send(
        &mut self,
        state: &AppState,
        ctx: &mut ForwardContext,
        endpoint: &str,
        mut req: ProviderRequest,
        account: &AccountId,
    ) -> Result<(reqwest::Response, ProviderRequest), SendError> {
        loop {
            let priority = ctx.priority();
            let response = state
                .uplinks
                .send(endpoint, &req, priority, &mut ctx.dispatched)
                .await?;
            let status = response.status();
            if status.is_success() {
                self.known
                    .count_answered(&self.plan, self.whole.body.len(), req.body.len());
                // The answer can stream for minutes; the conversation is not
                // needed for that.
                self.turn.release();
                self.whole.body = Bytes::new();
                return Ok((response, req));
            }
            // Without a thread the error is about the client's own request.
            if self.plan == threads::Plan::Whole || !matches!(status.as_u16(), 400 | 404) {
                return Ok((response, req));
            }
            // An error that breaks off or never ends is still a refusal.
            let body = tokio::time::timeout(REFUSAL_READ_TIMEOUT, response.bytes()).await;
            let body = body.ok().and_then(Result::ok).unwrap_or_default();
            let next = threads::after_refusal(&self.plan, &body);
            ctx.log(format!(
                "=== THREAD REFUSED {status} ===\n{}",
                condense_error_body(&body)
            ));
            self.known.count_refused(req.body.len());
            self.known.forget(&self.turn, account);
            tracing::debug!(%account, sent = ?self.plan, ?next, "message thread refused");
            self.plan = next;
            req = self.request();
        }
    }

    /// Remember a finished answer, so the next turn can go on from it.
    fn record(self, account: &AccountId, body: &[u8], streamed: bool) {
        if let Some(answer) = threads::Answer::read(body, streamed) {
            let now = std::time::Instant::now();
            self.known
                .record(&self.turn, account, &self.plan, answer, now);
        }
    }
}

/// A question about what an agent is doing, cut down to its last steps
/// ([`progress::shorten`]).
struct Shortened {
    /// The request as the client sent it.
    whole: ProviderRequest,
}

impl Shortened {
    /// Shorten `req` when it is such a question. `None` leaves it as it is.
    fn new(state: &AppState, ctx: &ForwardContext, req: &mut ProviderRequest) -> Option<Self> {
        // "off" promises every conversation as the client sent it.
        if state.config.proxy.claude_threads == crate::config::ClaudeThreads::Off
            || ctx.kind.as_deref() != Some("progress")
            || ctx.path_query.split('?').next() != Some("/v1/messages")
        {
            return None;
        }
        let short = progress::shorten(&req.body)?;
        let whole = req.clone();
        req.body = short;
        Some(Self { whole })
    }

    /// Send the short request, and the client's own when the API refuses it: a
    /// request that works without llmux must work through it.
    async fn send(
        self,
        state: &AppState,
        ctx: &mut ForwardContext,
        endpoint: &str,
        req: ProviderRequest,
    ) -> Result<(reqwest::Response, ProviderRequest), SendError> {
        let priority = ctx.priority();
        let uplinks = &state.uplinks;
        let response = uplinks
            .send(endpoint, &req, priority, &mut ctx.dispatched)
            .await?;
        let status = response.status();
        if !matches!(status.as_u16(), 400 | 404 | 413 | 422) {
            return Ok((response, req));
        }
        tracing::info!(id = ctx.activity_id, %status, "shortened progress request refused, sending it whole");
        let response = uplinks
            .send(endpoint, &self.whole, priority, &mut ctx.dispatched)
            .await?;
        Ok((response, self.whole))
    }
}

/// Headers stripped from the upstream response before relaying. We never
/// decompress (accept-encoding was dropped on the way up), so
/// `content-encoding` passes through untouched; `content-length` is
/// recomputed by hyper from the (byte-identical) relayed body.
fn sanitize_response_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = headers.clone();
    for name in [
        "transfer-encoding",
        "connection",
        "keep-alive",
        "trailer",
        "upgrade",
        "proxy-authenticate",
        "content-length",
    ] {
        out.remove(name);
    }
    out
}

/// Terminal relay of an upstream response. SSE bodies stream through
/// byte-identically with usage extraction on the side; everything else is
/// buffered (Node parity — enables body logging + usage extraction from
/// non-streaming JSON). The lease rides along until the body is fully
/// delivered.
/// Byte-identity relay of an upstream response.
///
/// `upstream_meta` is `Some` only when the proxy REWROTE the request on the way
/// up while still speaking the client's wire format — i.e. openrouter (swapped
/// `model`, dropped anthropic-only betas, another host and credential). The
/// anthropic passthrough passes `None`: there the client bytes ARE the upstream
/// bytes, which is the 2-payload case. Keeping the rewritten half is a
/// documented contract, not a nicety — README.md advertises the raw viewer
/// "over all four wire legs" and docs/ai-debugger.md promises the raw bytes of
/// both halves of every exchange; recording the CLIENT request as though it
/// were the upstream one would make the viewer lie exactly where a
/// model-routing incident is diagnosed.
async fn relay(
    state: &AppState,
    ctx: &mut ForwardContext,
    lease: crate::scheduler::AccountLease,
    account: AccountId,
    response: reqwest::Response,
    upstream_meta: Option<UpstreamMeta>,
    threaded: Option<Threaded>,
) -> Response {
    let status = response.status();
    // Two header sets, deliberately: `headers` is what the CLIENT receives
    // (hop-by-hop stripped, content-length recomputed by hyper), while
    // `upstream_response_headers` is what the UPSTREAM actually sent. The raw
    // viewer's upstream leg must show the latter — recording the sanitized set
    // there would quietly turn "wire truth" into "wire truth, edited by us".
    // Only materialized when there IS an upstream leg to attach it to.
    let upstream_response_headers = upstream_meta
        .as_ref()
        .map(|_| redacted_header_pairs(response.headers()));
    let headers = sanitize_response_headers(response.headers());
    ctx.log(format!(
        "=== RESPONSE {status} ===\n{}",
        format_headers(response.headers())
    ));
    let is_sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("text/event-stream"));

    let delivery =
        (is_sse && status.is_success() && ctx.native.is_some() && state.events.is_some())
            .then(ReturnActivity::default);
    let body = if is_sse {
        let mut relay = ctx.take_relay_capture(state, &account);
        relay.activity.delivery = delivery.clone();
        // Capture the same sanitized headers and byte-identical SSE the client receives.
        let raw_io_res_headers = relay
            .raw_io_path
            .as_ref()
            .map(|_| redacted_header_pairs(&headers));
        let raw_io_group = relay.activity.meta.group.clone();
        let raw_io_model = relay.activity.meta.model.clone();
        let raw_io_max_body = state.config.raw_io.max_body_bytes;
        // A thread goes on only from an answer that was read to its end.
        let tee_limit = match &threaded {
            Some(_) => raw_io_max_body.max(threads::ANSWER_BYTES),
            None => raw_io_max_body,
        };
        // The upstream RESPONSE half is byte-identical to the client's here (no
        // transform), so it is filled from the same tee; only the REQUEST half
        // differs, and that is the half worth keeping.
        let raw_io_upstream_meta = upstream_meta;
        let raw_io_upstream_res_headers = upstream_response_headers.clone();
        // The speed the request asked for each attempt, for the sub-usages a
        // fallback turn or an advisor call reports (#278).
        let requested_speed = sse::RequestedSpeed::from_body(&ctx.body);
        sse::passthrough_body(
            response,
            BODY_LOG_LIMIT,
            tee_limit,
            std::time::Duration::from_secs(state.config.proxy.forward_idle_timeout_secs),
            ctx.note_reasoning(state, &account),
            move |mut usage, captured, raw_captured, error, timing: sse::StreamTiming| {
                // First: the client may already be sending its next turn.
                if let Some(threaded) = threaded {
                    let whole = raw_captured.total() == raw_captured.bytes().len();
                    if status.is_success() && error.is_none() && whole {
                        threaded.record(&account, raw_captured.bytes(), true);
                    }
                }
                let raw_kept = raw_captured.bytes();
                let raw_kept = &raw_kept[..raw_kept.len().min(raw_io_max_body)];
                usage.mark_sub_speeds(&requested_speed);
                // Provider failure = transport break OR a protocol-level SSE
                // `error` event (arrives under a clean HTTP 200).
                let upstream_error = provider_failure(
                    timing.client_gone,
                    error.is_some(),
                    false,
                    timing.saw_error_event,
                );
                if let Some(error) = error.as_ref().filter(|_| upstream_error) {
                    tracing::warn!(id = relay.activity.activity_id, %account, %error, "upstream broke off in the middle of an answer");
                }
                relay.totals.record_usage(&account, &usage);
                // Best-effort: write the raw record from the FULL raw-io tee
                // (whatever was captured, even on a mid-stream disconnect/error).
                // `raw_captured` carries the bounded prefix + the total streamed
                // length, so an over-cap body is marker-truncated accurately.
                crate::proxy::raw_io::capture_streamed(
                    relay.raw_io_path.as_deref(),
                    relay.activity.activity_id,
                    raw_io_group,
                    raw_io_model,
                    Some(account.0.clone()),
                    Some(lease.lane().pool.0.clone()),
                    Some(status.as_u16()),
                    Some(
                        u64::try_from(relay.activity.started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                    ),
                    &relay.raw_io_request,
                    raw_kept,
                    raw_captured.total(),
                    raw_io_max_body,
                    relay.raw_io_req_headers,
                    raw_io_res_headers,
                    raw_io_upstream_meta.map(|m| {
                        m.into_raw(
                            raw_io_max_body,
                            Some(crate::proxy::raw_io::bounded_body_streamed(
                                raw_kept,
                                raw_captured.total(),
                            )),
                            raw_io_upstream_res_headers,
                        )
                    }),
                );
                if relay.log_enabled {
                    relay.sections.push(format!(
                        "=== RESPONSE BODY (streamed, first {} bytes) ===\n{}",
                        captured.len(),
                        String::from_utf8_lossy(&captured)
                    ));
                    if let Some(error) = error {
                        relay
                            .sections
                            .push(format!("=== ERROR ===\nstream aborted: {error}"));
                    }
                    if let Some(logger) = relay.logger {
                        logger.write(relay.request_id, relay.sections);
                    }
                }
                let class = served_class(usage.unbilled_refusal, usage.us_inference);
                relay
                    .activity
                    .finish(status, usage, class, timing, upstream_error);
                // The lease (and its in-flight pin) lives exactly as long as
                // the stream: dropped here, when the relay finishes.
                drop(lease);
            },
        )
    } else {
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(err) => {
                // Body died before we sent anything to the client —
                // transient per the taxonomy (client retries).
                let err = error_chain(&err);
                tracing::warn!(id = ctx.activity_id, %account, error = %err, "upstream body read failed");
                ctx.log(format!("=== ERROR ===\nbody read failed: {err}"));
                ctx.flush_log(state);
                ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                return transient_response(&format!("upstream body read failed: {err}"));
            }
        };
        if let Some(threaded) = threaded.filter(|_| status.is_success()) {
            threaded.record(&account, &bytes, false);
        }
        if let Some(sent_back) = &ctx.reasoning {
            let message = serde_json::from_slice(&bytes).unwrap_or_default();
            state
                .reasoning
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .note(affinity::Answer::to(sent_back).whole(&message), &account);
        }
        let usage = usage_from_json_body(&bytes);
        state.totals.record_usage(&account, &usage);
        ctx.log(format!(
            "=== RESPONSE BODY ({} bytes) ===\n{}",
            bytes.len(),
            body_excerpt(&bytes)
        ));
        ctx.flush_log(state);
        // Raw-io capture (Feature B): the full non-streaming body, already
        // materialized to relay it — no extra read, no hot-path effect. The
        // upstream half is present only when the request was rewritten on the
        // way up (openrouter); its RESPONSE bytes are the same ones the client
        // gets, since this relay performs no transform.
        let raw_io_max_body = state.config.raw_io.max_body_bytes;
        let upstream_raw = upstream_meta.map(|m| {
            m.into_raw(
                raw_io_max_body,
                Some(crate::proxy::raw_io::bounded_body(&bytes, raw_io_max_body)),
                upstream_response_headers,
            )
        });
        ctx.capture_raw_io(
            state,
            Some(&account),
            status,
            &bytes,
            Some(&headers),
            upstream_raw,
        );
        ctx.emit_finished(state, Some(&account), status, Some(usage));
        drop(lease);
        axum::body::Body::from(bytes)
    };

    let mut out = Response::new(body);
    if let Some(delivery) = delivery {
        out.extensions_mut().insert(delivery);
    }
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    out
}

/// Bound CPU work independently of inference. The permit follows the worker
/// even if the waiting HTTP client disconnects after the job has started.
async fn count_prompt(prompt: responses_request::Prompt) -> Result<u64, ProviderError> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let permit = SLOTS
        .acquire()
        .await
        .map_err(|_| ProviderError::Convert("count queue closed".into()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        prompt.estimate()
    })
    .await
    .map_err(|_| ProviderError::Convert("local count worker failed".into()))
}

/// Local counts never create inference usage. Gemini and OpenRouter retain
/// the original source heuristic; Responses preflight supplies its own count.
fn translate_count_tokens_response(
    state: &AppState,
    ctx: &mut ForwardContext,
    account: &AccountId,
    served: BackendGroup,
    validated: Option<u64>,
) -> Response {
    let estimate = validated.unwrap_or_else(|| {
        serde_json::from_slice::<serde_json::Value>(&ctx.body)
            .map(|v| responses::estimate_input_tokens(&v))
            .unwrap_or(1)
    });
    ctx.log(format!(
        "=== RESPONSE ({served} count_tokens estimate: {estimate}) ==="
    ));
    ctx.flush_log(state);
    ctx.emit_finished(state, Some(account), StatusCode::OK, None);
    let body = serde_json::json!({ "input_tokens": estimate });
    let mut response = Response::new(axum::body::Body::from(body.to_string()));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if validated.is_some() {
        response
            .headers_mut()
            .insert(TOKEN_COUNT_HEADER, HeaderValue::from_static("estimate"));
    }
    response
}

/// The stream converter behind [`relay_translate`]: one per request, picked
/// by the served group. Codex, grok and the auto classifier speak Responses
/// SSE; gemini speaks Cloud Code `streamGenerateContent` SSE. Both arms emit
/// Anthropic SSE and expose the same accessor set, so the relay reads them
/// through this one type.
#[derive(Debug)]
enum TranslateConverter {
    Responses(Box<responses::ResponsesSseConverter>),
    Gemini(Box<gemini::GeminiSseConverter>),
    /// The Gemini API ingress served natively by the gemini group: Cloud
    /// Code frames in, public genai frames out (not Anthropic SSE — the
    /// ingress's `adapt` relays them as they are). Always streamed, so the
    /// aggregate path never sees it.
    GenAi(Box<super::genai::response::NativeStream>),
}

impl From<responses::ResponsesSseConverter> for TranslateConverter {
    fn from(converter: responses::ResponsesSseConverter) -> Self {
        Self::Responses(Box::new(converter))
    }
}

impl From<gemini::GeminiSseConverter> for TranslateConverter {
    fn from(converter: gemini::GeminiSseConverter) -> Self {
        Self::Gemini(Box::new(converter))
    }
}

impl TranslateConverter {
    fn for_client(self, endpoint: crate::tui::Endpoint, safeguards: bool) -> Self {
        match self {
            Self::Responses(mut c) => {
                c.endpoint = endpoint;
                Self::Responses(Box::new(c.with_safeguards_requested(safeguards)))
            }
            Self::Gemini(mut c) => {
                c.endpoint = endpoint;
                Self::Gemini(Box::new(c.with_safeguards_requested(safeguards)))
            }
            Self::GenAi(c) => Self::GenAi(c),
        }
    }

    /// The aggregated Messages JSON for a non-streaming client. `None` for
    /// the native genai relay, which is never aggregated here.
    fn into_message_json(self) -> Option<serde_json::Value> {
        match self {
            Self::Responses(c) => c.into_message_json(),
            Self::Gemini(c) => c.into_message_json(),
            Self::GenAi(_) => None,
        }
    }

    /// Upstream error message, when the stream ended in an error.
    fn error_message(&self) -> Option<&str> {
        match self {
            Self::Responses(c) => c.error_message(),
            Self::Gemini(c) => c.error_message(),
            Self::GenAi(c) => c.error_message(),
        }
    }

    /// The provider refused the request itself, so a resend cannot help.
    fn rejected(&self) -> bool {
        matches!(self, Self::Responses(c) if c.rejected())
    }

    /// Verbatim upstream usage object, for the trace.
    fn raw_usage(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Responses(c) => c.raw_usage(),
            Self::Gemini(c) => c.raw_usage(),
            Self::GenAi(c) => c.raw_usage(),
        }
    }

    /// Count of real upstream SSE events parsed so far.
    fn events_seen(&self) -> u64 {
        match self {
            Self::Responses(c) => c.events_seen(),
            Self::Gemini(c) => c.events_seen(),
            Self::GenAi(c) => c.events_seen(),
        }
    }
}

impl sse::SseTransform for TranslateConverter {
    fn on_event(&mut self, event: &str) -> Vec<u8> {
        match self {
            Self::Responses(c) => c.on_event(event),
            Self::Gemini(c) => c.on_event(event),
            Self::GenAi(c) => c.on_event(event),
        }
    }

    fn on_unconfirmed(&mut self, event: &str, reason: sse::Unconfirmed) -> Vec<u8> {
        match self {
            Self::Responses(c) => c.on_unconfirmed(event, reason),
            Self::Gemini(c) => c.on_unconfirmed(event, reason),
            Self::GenAi(c) => c.on_unconfirmed(event, reason),
        }
    }

    fn on_end(&mut self) -> Vec<u8> {
        match self {
            Self::Responses(c) => c.on_end(),
            Self::Gemini(c) => c.on_end(),
            Self::GenAi(c) => c.on_end(),
        }
    }

    fn usage(&self) -> sse::StreamUsage {
        match self {
            Self::Responses(c) => c.usage(),
            Self::Gemini(c) => c.usage(),
            Self::GenAi(c) => c.usage(),
        }
    }
}

fn phase_session(
    state: &AppState,
    tenant: Option<&str>,
    body: &serde_json::Value,
) -> Option<responses::PhaseSession> {
    let identity = super::auto_classifier::identity(tenant, body)?;
    Some(responses::PhaseSession::new(
        state.late_phases.clone(),
        identity,
    ))
}

fn restore_late_phases(state: &AppState, tenant: Option<&str>, body: Bytes) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    if phase_session(state, tenant, &value).is_some_and(|session| session.restore(&mut value)) {
        return Bytes::from(value.to_string());
    }
    body
}

/// The converter for one translate-path response, by served group: grok and
/// gemini from their providers, codex (or the auto classifier's pinned
/// model) otherwise. Gemini reuses the `(stamp, sessionId)` recorded at
/// dispatch so streamed signatures land under the key the next turn reads.
fn translate_converter(
    state: &AppState,
    ctx: &ForwardContext,
    served: BackendGroup,
) -> TranslateConverter {
    // The Gemini API ingress on its native backend relays Cloud Code's own
    // frames (unwrapped), never a Messages conversion.
    if served == BackendGroup::Gemini
        && matches!(ctx.native, Some(ingress::NativeInput::GenAi { .. }))
    {
        return TranslateConverter::GenAi(Box::default());
    }
    // Parsed once for every per-request knob below.
    let body =
        serde_json::from_slice::<serde_json::Value>(&ctx.body).unwrap_or(serde_json::Value::Null);
    let converter = if served == BackendGroup::Gemini {
        let (stamp, session_id) = ctx
            .gemini_converter
            .clone()
            .unwrap_or_else(|| gemini_converter_keys(state, &body));
        TranslateConverter::from(state.gemini.converter(stamp, session_id))
    } else {
        // A routed coding helper still uses its caller's tools. Only the
        // monitor and tool-free utility prompts skip conversation replay.
        let flavor = if served == BackendGroup::Grok {
            responses::ResponsesFlavor::Grok
        } else {
            responses::ResponsesFlavor::Codex
        };
        let converter = match &ctx.auto_classifier {
            Some(route) => responses::ResponsesSseConverter::with_model(route.meta().0)
                .with_tag(flavor.label()),
            None if served == BackendGroup::Grok => state.grok.converter(),
            None => state.codex.converter(),
        };
        let claude_code = ctx.native.is_none() && claude_cli(&ctx.headers);
        let replay = ctx.auto_classifier.is_none()
            || body["tools"].as_array().is_some_and(|t| !t.is_empty());
        let phase = replay && (claude_code || ctx.responses_input().is_some());
        let session = if claude_code && phase && body["stream"] == true {
            phase_session(state, ctx.tenant.as_deref(), &body)
        } else {
            None
        };
        let converter = if ctx.responses_input().is_some() {
            converter.with_indexed_return()
        } else {
            converter.with_client_delivery(claude_code, session)
        };
        TranslateConverter::from(
            converter
                .with_reasoning_replay(
                    (replay && responses::requests_thinking(&body)).then_some(flavor),
                )
                .with_phase_replay(phase.then_some(flavor)),
        )
    };
    converter.for_client(
        ctx.endpoint_origin,
        responses::requests_tool_use_review(&body),
    )
}

/// `(client model stamp, sessionId)` for the gemini converter answering a
/// request built from the Anthropic Messages `body`.
fn gemini_converter_keys(state: &AppState, body: &serde_json::Value) -> (String, String) {
    (
        state.gemini.client_model_stamp(body),
        gemini::session_id_for(body),
    )
}

/// Terminal relay for a translate-path (codex/grok/gemini) upstream response.
/// Every request goes upstream streaming, so a 2xx IS an SSE stream by
/// contract (Responses events for codex/grok, Cloud Code
/// `streamGenerateContent` events for gemini) — the real chatgpt.com backend sends
/// streaming 200s with NO `content-type` header at all (live capture
/// 2026-06-12), so sniffing the header would misclassify good streams. 2xx
/// therefore always enters the transform path: converted to Anthropic SSE on
/// the fly (streaming clients) or aggregated into one Messages JSON document
/// (non-streaming clients); a 2xx body that is not actually SSE terminates
/// with a clean Anthropic `error` event from the converter. Non-2xx bodies
/// are wrapped into Anthropic error shapes — upstream bytes are NEVER relayed
/// verbatim (the client speaks the Anthropic wire format only).
#[allow(clippy::too_many_arguments)]
async fn relay_translate(
    state: &AppState,
    ctx: &mut ForwardContext,
    lease: crate::scheduler::AccountLease,
    account: AccountId,
    response: reqwest::Response,
    client_stream: bool,
    served: BackendGroup,
    upstream_meta: Option<UpstreamMeta>,
) -> Response {
    let quota_headers = if ctx.kind.as_deref() == Some("quota")
        && ctx
            .auto_classifier
            .as_ref()
            .is_some_and(|r| r.group() == BackendGroup::Codex)
    {
        let mut headers = HeaderMap::new();
        for (name, value) in response.headers() {
            if name.as_str().starts_with("x-codex-") {
                headers.insert(name.clone(), value.clone());
            }
        }
        headers.insert("x-llmux-quota-source", HeaderValue::from_static("codex"));
        headers.insert(
            "x-llmux-quota-mode",
            HeaderValue::from_static("availability"),
        );
        headers
    } else {
        HeaderMap::new()
    };
    let status = response.status();
    // Request trace (best-effort): input breakdown captured now from the
    // inbound body, terminal outcome written at each return below. `model` is
    // what the request is served as (the per-request resolved upstream
    // model). Grok rides the same trace file as codex (model field
    // identifies the provider).
    let (trace_enabled, trace_model) = match served {
        BackendGroup::Grok => (state.config.grok.trace, ctx.grok_meta(state).0),
        BackendGroup::Gemini => (
            state.config.gemini.trace,
            state.gemini.request_meta(&ctx.body).0,
        ),
        _ => (state.config.codex.trace, ctx.codex_meta(state).0),
    };
    let trace = crate::proxy::codex_trace::CodexTrace::from_request(
        trace_enabled,
        ctx.activity_id,
        &ctx.path_query,
        Some(trace_model),
        &ctx.body,
    );
    ctx.log(format!(
        "=== RESPONSE {status} ({served}) ===\n{}",
        format_headers(response.headers())
    ));
    if !status.is_success() {
        // classify() already diverted 401/429/5xx; what lands here is a 4xx
        // error body — wrapped into an Anthropic-shaped error.
        let error_headers = response.headers().clone();
        let bytes = response.bytes().await.unwrap_or_default();
        ctx.log(format!(
            "=== RESPONSE BODY ({} bytes) ===\n{}",
            bytes.len(),
            body_excerpt(&bytes)
        ));
        ctx.flush_log(state);
        // A Google ToS suspension is an ACCOUNT verdict, not a request one:
        // bench it (guarded — a re-login since the lease keeps its health) so
        // the scheduler stops sending traffic to it, and tell the operator
        // why. The client still gets the wrapped error below.
        if served == BackendGroup::Gemini
            && status == StatusCode::FORBIDDEN
            && gemini_tos_suspended(&bytes)
        {
            tracing::warn!(id = ctx.activity_id, account = %account, "gemini 403: Google suspended Antigravity access (ToS); benching");
            state.record_auth_failure(
                &account,
                lease.fingerprint(),
                Some(status),
                "provider access suspended",
                crate::auth_cause::AuthCause::AccessSuspended,
            );
            state.emit(ActivityEvent::Error {
                context: Some("upstream".into()),
                message: format!("{account}: {GEMINI_TOS_MESSAGE}"),
            });
        }
        let (out_status, error_type) = if status == StatusCode::BAD_REQUEST {
            (status, "invalid_request_error")
        } else {
            (status, "api_error")
        };
        trace.write_error(
            &format!("{served} upstream {out_status}: {}", body_excerpt(&bytes)),
            0,
            ctx.started.elapsed().as_millis(),
        );
        // Raw-io 4-payload capture: the CLIENT leg is the Anthropic-shaped
        // error the client actually receives (built once below and returned),
        // NOT the provider's verbatim bytes — those are the exchange llmux
        // never forwards. The upstream half carries the rewritten request +
        // the provider's real error reply.
        let max_body = state.config.raw_io.max_body_bytes;
        let upstream_raw = upstream_meta.map(|m| {
            m.into_raw(
                max_body,
                Some(crate::proxy::raw_io::bounded_body(&bytes, max_body)),
                Some(redacted_header_pairs(&error_headers)),
            )
        });
        let client_message = format!("{served} upstream: {}", body_excerpt(&bytes));
        let client_json = serde_json::json!({
            "type": "error",
            "error": { "type": error_type, "message": client_message },
        })
        .to_string();
        let mut client_headers = HeaderMap::new();
        client_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        ctx.capture_raw_io(
            state,
            Some(&account),
            out_status,
            client_json.as_bytes(),
            Some(&client_headers),
            upstream_raw,
        );
        ctx.emit_finished(state, Some(&account), out_status, None);
        drop(lease);
        let mut client_error = Response::new(axum::body::Body::from(client_json));
        *client_error.status_mut() = out_status;
        client_error.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        return client_error;
    }

    if client_stream && ctx.auto_classifier.as_ref().is_none_or(|r| !r.is_monitor()) {
        // Account from the converter's measurements, never from the public
        // Messages counters, which may include schema-required placeholders.
        let converter = translate_converter(state, ctx, served);
        let mut relay = ctx.take_relay_capture(state, &account);
        let delivery =
            (ctx.native.is_some() && state.events.is_some()).then(ReturnActivity::default);
        relay.activity.delivery = delivery.clone();
        // 4-payload split (UI-8): the transform relay synthesizes its own SSE
        // response, so the CLIENT response headers are the synthesized ones
        // (mirroring what `out` sets below); the upstream's real headers
        // (request ids, ratelimits) ride in the record's `upstream` half.
        let compat_pairs = compatibility_header_pairs(ctx.compatibility.as_ref());
        let raw_io_res_headers = relay.raw_io_path.as_ref().map(|_| {
            let mut pairs = vec![
                ("content-type".to_string(), "text/event-stream".to_string()),
                ("cache-control".to_string(), "no-cache".to_string()),
            ];
            // The compatibility headers are part of what the client received,
            // so the captured client leg must show them too.
            pairs.extend(
                compat_pairs
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.clone())),
            );
            pairs.extend(redacted_header_pairs(&quota_headers));
            pairs
        });
        let raw_io_upstream_res_headers = relay
            .raw_io_path
            .as_ref()
            .map(|_| redacted_header_pairs(response.headers()));
        let raw_io_group = relay.activity.meta.group.clone();
        let raw_io_model = relay.activity.meta.model.clone();
        let raw_io_max_body = state.config.raw_io.max_body_bytes;
        // With capture off, a 0 tee limit keeps the relay from copying (and
        // pinning up to 2×max_body_bytes of) stream bytes that `finish` would
        // only throw away (hotpath review).
        let raw_io_tee_limit = if relay.raw_io_path.is_some() {
            raw_io_max_body
        } else {
            0
        };
        let body = sse::transform_body(
            response,
            converter,
            BODY_LOG_LIMIT,
            raw_io_tee_limit,
            ctx.note_reasoning(state, &account),
            move |usage,
                  captured,
                  raw_captured,
                  upstream_captured,
                  error,
                  converter,
                  client_gone,
                  timing: sse::StreamTiming| {
                // Provider-health truth: a transport break, a converter-
                // level protocol failure (codex/grok `response.failed` — the
                // converter preserves its message), or an SSE `error` event
                // is a provider failure even under a client-200.
                let upstream_error = provider_failure(
                    client_gone,
                    error.is_some(),
                    converter.error_message().is_some(),
                    timing.saw_error_event,
                );
                if let Some(error) = error.as_ref().filter(|_| upstream_error) {
                    tracing::warn!(id = relay.activity.activity_id, %account, %error, "upstream broke off in the middle of an answer");
                }
                relay.totals.record_usage(&account, &usage);
                // Raw-io capture: request + the FULL emitted-SSE tee (best-effort;
                // on a client disconnect we still record whatever was delivered).
                // `raw_captured` carries the bounded prefix + the total emitted
                // length, so an over-cap body is marker-truncated accurately.
                // The upstream half joins the rewritten request with the
                // verbatim pre-transform reply tee (same bounded shape).
                let upstream_raw = upstream_meta.map(|m| {
                    m.into_raw(
                        raw_io_max_body,
                        Some(crate::proxy::raw_io::bounded_body_streamed(
                            upstream_captured.bytes(),
                            upstream_captured.total(),
                        )),
                        raw_io_upstream_res_headers,
                    )
                });
                crate::proxy::raw_io::capture_streamed(
                    relay.raw_io_path.as_deref(),
                    relay.activity.activity_id,
                    raw_io_group,
                    raw_io_model,
                    Some(account.0.clone()),
                    Some(lease.lane().pool.0.clone()),
                    Some(StatusCode::OK.as_u16()),
                    Some(
                        u64::try_from(relay.activity.started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                    ),
                    &relay.raw_io_request,
                    raw_captured.bytes(),
                    raw_captured.total(),
                    raw_io_max_body,
                    relay.raw_io_req_headers,
                    raw_io_res_headers,
                    upstream_raw,
                );
                // Codex trace: terminal outcome of the streamed request. A
                // client disconnect mid-stream, an upstream stream error, or a
                // clean completion are distinct outcomes for diagnosis.
                let duration_ms = relay.activity.started.elapsed().as_millis();
                let upstream_events = converter.events_seen();
                if client_gone {
                    trace.write_client_disconnect(upstream_events, duration_ms);
                } else if let Some(error) = &error {
                    trace.write_error(
                        &format!("stream aborted: {error}"),
                        upstream_events,
                        duration_ms,
                    );
                } else {
                    trace.write_completed(converter.raw_usage(), upstream_events, duration_ms);
                }
                if relay.log_enabled {
                    relay.sections.push(format!(
                        "=== RESPONSE BODY (translate→anthropic, first {} bytes) ===\n{}",
                        captured.len(),
                        String::from_utf8_lossy(&captured)
                    ));
                    if let Some(error) = error {
                        relay
                            .sections
                            .push(format!("=== ERROR ===\nstream aborted: {error}"));
                    }
                    if let Some(logger) = relay.logger {
                        logger.write(relay.request_id, relay.sections);
                    }
                }
                relay.activity.finish(
                    StatusCode::OK,
                    usage,
                    crate::pricing::PriceClass::STANDARD,
                    timing,
                    upstream_error,
                );
                // Lease pinned for the stream's whole lifetime, as always.
                drop(lease);
            },
        );
        let mut out = Response::new(body);
        if let Some(delivery) = delivery {
            out.extensions_mut().insert(delivery);
        }
        out.headers_mut().extend(quota_headers);
        *out.status_mut() = StatusCode::OK;
        out.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        out.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        // What this request lost in translation, on the streamed leg.
        apply_compatibility_headers(out.headers_mut(), ctx.compatibility.as_ref());
        return out;
    }

    // Non-streaming client: consume the whole upstream stream through the
    // converter, then answer with the aggregated Messages JSON.
    use tokio_stream::StreamExt as _;
    let mut converter = translate_converter(state, ctx, served);
    let mut note_reasoning = ctx.note_reasoning(state, &account);
    // Cloned before `bytes_stream()` consumes the response — the aggregate
    // raw-io capture below wants the upstream response headers.
    let upstream_headers = response.headers().clone();
    // Upstream tee (UI-8, 4-payload): the verbatim pre-transform reply, bounded
    // like every other raw-io body. Only observed when capture is on.
    let raw_io_max_body = state.config.raw_io.max_body_bytes;
    let mut upstream_tee = ctx
        .raw_io_path(state)
        .is_some()
        .then(|| sse::RawCapture::new(raw_io_max_body));
    let mut events = sse::EventBuffer::new();
    let mut timing = sse::StreamTiming::default();
    let mut stream = Box::pin(response.bytes_stream());
    let mut classifier_bytes = 0usize;
    let mut transport_error = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(chunk) => {
                classifier_bytes = classifier_bytes.saturating_add(chunk.len());
                if ctx.auto_classifier.as_ref().is_some_and(|r| r.is_monitor())
                    && classifier_bytes > super::auto_classifier::RESPONSE_LIMIT
                {
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        "api_error",
                        "auto classifier response exceeded its buffer limit",
                    );
                }
                timing.on_chunk();
                if let Some(tee) = upstream_tee.as_mut() {
                    tee.push(&chunk);
                }
                for frame in events.frames(&chunk, false) {
                    frame.show(&mut note_reasoning);
                    timing.on_payload(&frame.transform(&mut converter, false));
                }
            }
            Err(err) => {
                let err = error_chain(&err);
                tracing::warn!(id = ctx.activity_id, %account, error = %err, "codex upstream stream failed");
                transport_error = Some(err);
                break;
            }
        }
    }
    timing.on_stream_end();
    for frame in events.frames(&[], true) {
        timing.on_payload(&frame.transform(&mut converter, transport_error.is_some()));
    }
    timing.on_payload(&converter.on_end());
    let usage = converter.usage();
    state.totals.record_usage(&account, &usage);
    if let Some(err) = transport_error {
        // No body has gone to the client, but the provider may already have
        // reported billable usage. Keep the transient HTTP failure either way.
        let message = format!("codex upstream stream failed: {err}");
        ctx.log(format!("=== ERROR ===\n{message}"));
        ctx.flush_log(state);
        trace.write_error(
            &message,
            converter.events_seen(),
            ctx.started.elapsed().as_millis(),
        );
        let class = served_class(usage.unbilled_refusal, usage.us_inference);
        ctx.activity(state, Some(&account)).finish(
            StatusCode::BAD_GATEWAY,
            usage,
            class,
            timing,
            true,
        );
        return transient_response(&message);
    }
    // Capture converter-level trace detail BEFORE into_message_json consumes it.
    let trace_raw_usage = converter.raw_usage().cloned();
    let trace_events_seen = converter.events_seen();
    let trace_duration_ms = ctx.started.elapsed().as_millis();
    let error_message = converter.error_message().map(str::to_string);
    let rejected = converter.rejected();
    let result = match converter.into_message_json() {
        Some(mut message) => {
            if let Some(route) = &ctx.auto_classifier {
                if let Err(detail) = route.finish(&mut message) {
                    trace.write_error(detail, trace_events_seen, trace_duration_ms);
                    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, Some(usage));
                    return error_response(StatusCode::BAD_GATEWAY, "api_error", detail);
                }
            }
            ctx.log(format!(
                "=== RESPONSE BODY (codex aggregate) ===\n{message}"
            ));
            trace.write_completed(
                trace_raw_usage.as_ref(),
                trace_events_seen,
                trace_duration_ms,
            );
            // Raw-io capture: request + the aggregated Messages JSON the client
            // receives. Client response headers are the synthesized ones
            // (mirroring `out` below); the upstream's real headers + verbatim
            // pre-transform reply ride in the record's `upstream` half (UI-8).
            let buffered_stream =
                client_stream && ctx.auto_classifier.as_ref().is_some_and(|r| r.is_monitor());
            let message_bytes = if buffered_stream {
                super::auto_classifier::message_sse(&message)
            } else {
                message.to_string()
            };
            let mut client_headers = HeaderMap::new();
            client_headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(if buffered_stream {
                    "text/event-stream"
                } else {
                    "application/json"
                }),
            );
            // Same losses, same headers as the streamed leg — the aggregate
            // client must not have to ask twice to learn what was dropped.
            apply_compatibility_headers(&mut client_headers, ctx.compatibility.as_ref());
            client_headers.extend(quota_headers);
            let upstream_raw = upstream_meta.map(|m| {
                m.into_raw(
                    raw_io_max_body,
                    upstream_tee.take().map(|tee| {
                        crate::proxy::raw_io::bounded_body_streamed(tee.bytes(), tee.total())
                    }),
                    Some(redacted_header_pairs(&upstream_headers)),
                )
            });
            ctx.capture_raw_io(
                state,
                Some(&account),
                StatusCode::OK,
                message_bytes.as_bytes(),
                Some(&client_headers),
                upstream_raw,
            );
            let mut out = Response::new(axum::body::Body::from(message_bytes));
            *out.headers_mut() = client_headers;
            out
        }
        None => {
            let message =
                error_message.unwrap_or_else(|| "codex upstream produced no response".into());
            ctx.log(format!("=== ERROR ===\n{message}"));
            trace.write_error(&message, trace_events_seen, trace_duration_ms);
            // A failed or cut-short turn still bills the usage it reported.
            // on_end can also detect a failure after the final upstream chunk.
            timing.saw_error_event = true;
            let (status, kind) = if rejected {
                (StatusCode::BAD_REQUEST, "invalid_request_error")
            } else {
                (StatusCode::BAD_GATEWAY, "api_error")
            };
            error_response(status, kind, &message)
        }
    };
    let class = served_class(usage.unbilled_refusal, usage.us_inference);
    let aborted = timing.saw_error_event;
    ctx.activity(state, Some(&account))
        .finish(result.status(), usage, class, timing, aborted);
    ctx.flush_log(state);
    drop(lease);
    result
}

/// Whether a finished relay counts as a PROVIDER failure for perf accounting
/// (the `aborted` flag): any upstream termination — transport break,
/// converter-level protocol failure, or an SSE `error` event — but NEVER a
/// client disconnect: when the client walked away, every downstream signal
/// (including a converter truncation error) describes OUR cancellation, not
/// the provider. Pure so the exact production decision is unit-testable.
fn provider_failure(
    client_gone: bool,
    transport_error: bool,
    converter_error: bool,
    saw_error_event: bool,
) -> bool {
    !client_gone && (transport_error || converter_error || saw_error_event)
}

/// Millis from `start` to `at`, saturating (the pump's landmarks are always
/// at-or-after the request start; clamp instead of panicking if clocks say
/// otherwise).
fn ms_since(start: std::time::Instant, at: std::time::Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX)
}

/// Usage from a non-streaming JSON response body (`{"usage": {...}}`);
/// empty when there is none.
fn usage_from_json_body(body: &[u8]) -> sse::StreamUsage {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return sse::StreamUsage::default();
    };
    let Some(usage) = value.get("usage") else {
        return sse::StreamUsage::default();
    };
    // `fallback` content blocks name each declined attempt's refusal
    // category; the top-level `model` is the model that produced the message.
    let hops: Vec<sse::FallbackHop> = value
        .get("content")
        .and_then(serde_json::Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(sse::FallbackHop::from_block)
                .collect()
        })
        .unwrap_or_default();
    let written = usage
        .get("cache_creation_input_tokens")
        .and_then(serde_json::Value::as_u64);
    // Sub-inferences the counters below leave out, with how each one's speed
    // is decided.
    let (sub_usage, sub_speeds): (Vec<_>, Vec<_>) =
        sse::uncounted_iterations_with_speeds(usage, &hops)
            .unwrap_or_default()
            .into_iter()
            .unzip();
    sse::StreamUsage {
        input_tokens: usage["input_tokens"].as_u64(),
        output_tokens: usage["output_tokens"].as_u64(),
        // Cache counters present only when the upstream reported them (req8/9).
        cache_read_input_tokens: usage
            .get("cache_read_input_tokens")
            .and_then(serde_json::Value::as_u64),
        cache_creation_input_tokens: written,
        // The 1h-TTL subset and the web-search count, read as on the stream.
        cache_creation_extended: sse::extended_cache_writes(usage, written),
        web_search_requests: sse::web_search_requests(usage),
        // Sub-inferences the counters above leave out (advisor, compaction,
        // billed declined fallback attempts), billed under their own model.
        sub_usage,
        served_model: sse::fallback_served_model(
            usage,
            &hops,
            value.get("model").and_then(serde_json::Value::as_str),
        ),
        // #283: a refusal before any output in an unbilled category.
        unbilled_refusal: sse::unbilled_refusal(
            value.get("stop_reason").and_then(serde_json::Value::as_str),
            value
                .pointer("/stop_details/category")
                .and_then(serde_json::Value::as_str),
            usage["output_tokens"].as_u64(),
            false,
        ),
        // Claude fast mode and US-only inference, as served.
        served_fast: sse::served_speed(usage),
        us_inference: sse::us_inference(usage),
        sub_speeds,
    }
}

/// The price class the proxy marks on a finished request from what the
/// response reported serving: an unbilled Anthropic refusal
/// ([`sse::StreamUsage::unbilled_refusal`], #283) is
/// [`crate::pricing::PriceClass::UNBILLED`]; US-only inference
/// ([`sse::StreamUsage::us_inference`]) sets `us_inference`. The hub resolves
/// the rest (long context, Fast, dated rates); both marks only count on the
/// claude group ([`crate::pricing::PriceClass::resolve`]).
fn served_class(unbilled_refusal: bool, us_inference: bool) -> crate::pricing::PriceClass {
    // Both marks ride along: the hub prices the request itself at 0 when it
    // is unbilled, and still carries the geography into its sub-usages.
    crate::pricing::PriceClass {
        unbilled: unbilled_refusal,
        us_inference,
        ..crate::pricing::PriceClass::STANDARD
    }
}

/// Map observed stream usage into the activity-event token counts, carrying the
/// optional cache counters through to the model-usage rows.
fn reported_tokens(usage: &sse::StreamUsage) -> Option<TokenCounts> {
    (usage.input_tokens.is_some()
        || usage.output_tokens.is_some()
        || usage.cache_read_input_tokens.is_some()
        || usage.cache_creation_input_tokens.is_some()
        || usage.web_search_requests.is_some()
        || usage.unbilled_refusal)
        .then(|| token_counts(usage))
}

fn token_counts(usage: &sse::StreamUsage) -> TokenCounts {
    TokenCounts {
        cache_read: usage.cache_read_input_tokens,
        cache_creation: usage.cache_creation_input_tokens,
        cache_creation_extended: usage.cache_creation_extended,
        web_search_requests: usage.web_search_requests,
        ..TokenCounts::measured(usage.input_tokens, usage.output_tokens)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};

    use axum::routing::post;
    use axum::Router;

    use super::*;
    use crate::provider::anthropic;

    /// #283 on the JSON path: the refusal shape of
    /// build-with-claude/refusals-and-fallback ("What a refusal looks like",
    /// read 2026-11-11) is unbilled before any output unless its category is
    /// billed; its tokens stay recorded.
    #[test]
    fn json_refusal_before_any_output_is_unbilled_unless_its_category_is_billed() {
        let body = |category: &str, output: u64| {
            format!(
                r#"{{"id":"msg_01","type":"message","role":"assistant","model":"claude-fable-5","content":[],"stop_reason":"refusal","stop_details":{{"type":"refusal","category":{category},"explanation":"x"}},"usage":{{"input_tokens":412,"output_tokens":{output}}}}}"#
            )
        };
        for category in [r#""cyber""#, "null"] {
            let usage = usage_from_json_body(body(category, 0).as_bytes());
            assert!(usage.unbilled_refusal, "{category}");
            assert_eq!(usage.input_tokens, Some(412));
        }
        for category in crate::proxy::sse::BILLED_REFUSAL_CATEGORIES {
            let usage = usage_from_json_body(body(&format!("\"{category}\""), 0).as_bytes());
            assert!(!usage.unbilled_refusal, "{category}");
        }
        assert!(!usage_from_json_body(body(r#""cyber""#, 9).as_bytes()).unbilled_refusal);
        assert!(
            !usage_from_json_body(
                br#"{"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":0}}"#
            )
            .unbilled_refusal
        );
    }

    /// Claude fast mode and US-only inference on the JSON path: the served
    /// `usage.speed` and `usage.inference_geo`.
    #[test]
    fn json_body_usage_carries_the_served_speed_and_inference_geo() {
        let usage = usage_from_json_body(
            br#"{"model":"claude-opus-5-5","usage":{"input_tokens":8,"output_tokens":12,"speed":"fast","inference_geo":"us"}}"#,
        );
        assert_eq!((usage.served_fast, usage.us_inference), (Some(true), true));
        let usage = usage_from_json_body(
            br#"{"usage":{"input_tokens":8,"output_tokens":12,"speed":"standard","inference_geo":"global"}}"#,
        );
        assert_eq!(
            (usage.served_fast, usage.us_inference),
            (Some(false), false)
        );
        let usage = usage_from_json_body(br#"{"usage":{"input_tokens":8,"output_tokens":12}}"#);
        assert_eq!((usage.served_fast, usage.us_inference), (None, false));
    }

    #[test]
    fn json_body_usage_carries_the_extended_ttl_writes_and_web_searches() {
        // A non-streaming body reads the TTL split and the web-search count
        // exactly like the stream (prompt-caching and pricing pages, read
        // 2026-11-11), and both reach the activity event's token counts.
        let body = br#"{"type":"message","model":"claude-opus-5-5","usage":{"input_tokens":2048,"cache_read_input_tokens":1800,"cache_creation_input_tokens":248,"cache_creation":{"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":100},"output_tokens":503,"server_tool_use":{"web_search_requests":3}}}"#;
        let t = token_counts(&usage_from_json_body(body));
        assert_eq!(
            (
                t.cache_creation,
                t.cache_creation_extended,
                t.web_search_requests
            ),
            (Some(248), Some(100), Some(3))
        );
        // No split, no server tools: both unknown — priced exactly as before.
        let t = token_counts(&usage_from_json_body(
            br#"{"usage":{"input_tokens":1,"cache_creation_input_tokens":5,"output_tokens":1}}"#,
        ));
        assert_eq!(
            (
                t.cache_creation,
                t.cache_creation_extended,
                t.web_search_requests
            ),
            (Some(5), None, None)
        );
    }

    #[test]
    fn json_body_usage_keeps_the_top_level_and_carries_the_advisor_iteration() {
        let body = br#"{"type":"message","usage":{"input_tokens":1760,"cache_read_input_tokens":412,"cache_creation_input_tokens":0,"output_tokens":531,"iterations":[{"type":"message","input_tokens":412,"output_tokens":89},{"type":"advisor_message","model":"claude-fable-5-1","input_tokens":823,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1612},{"type":"message","input_tokens":1348,"cache_read_input_tokens":412,"output_tokens":442}]}}"#;
        let usage = usage_from_json_body(body);
        assert_eq!(
            token_counts(&usage),
            TokenCounts {
                missing: Default::default(),
                input: 1760,
                output: 531,
                cache_read: Some(412),
                cache_creation: Some(0),
                cache_creation_extended: None,
                web_search_requests: None,
            }
        );
        assert_eq!(
            usage.sub_usage,
            vec![crate::tui::SubUsage {
                model: Some("claude-fable-5-1".into()),
                tokens: TokenCounts {
                    missing: Default::default(),
                    input: 823,
                    output: 1612,
                    cache_read: Some(0),
                    cache_creation: Some(0),
                    cache_creation_extended: None,
                    web_search_requests: None,
                },
                price_class: crate::pricing::PriceClass::STANDARD,
            }]
        );
    }

    #[test]
    fn json_fallback_turn_is_priced_under_the_served_model_and_books_only_billed_hops() {
        // refusals-and-fallback (read 2026-11-11): the top-level `model` is
        // the model that produced the message; the declined attempt is billed
        // only for a billed category (or when it streamed output).
        let body = |category: &str| {
            serde_json::json!({
                "type": "message", "model": "claude-opus-4-8",
                "content": [
                    {"type": "fallback", "from": {"model": "claude-fable-5"},
                     "to": {"model": "claude-opus-4-8"},
                     "trigger": {"type": "refusal", "category": category}},
                    {"type": "text", "text": "Hi!"},
                ],
                "usage": {"input_tokens": 412, "output_tokens": 264,
                    "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
                    "iterations": [
                        {"type": "message", "model": "claude-fable-5", "input_tokens": 535,
                         "output_tokens": 0},
                        {"type": "fallback_message", "model": "claude-opus-4-8",
                         "input_tokens": 412, "output_tokens": 264}]},
            })
            .to_string()
        };
        let unbilled = usage_from_json_body(body("cyber").as_bytes());
        assert_eq!(unbilled.served_model.as_deref(), Some("claude-opus-4-8"));
        assert_eq!(
            (unbilled.input_tokens, unbilled.output_tokens),
            (Some(412), Some(264))
        );
        assert!(unbilled.sub_usage.is_empty(), "{:?}", unbilled.sub_usage);
        let billed = usage_from_json_body(body("bio").as_bytes());
        assert_eq!(billed.served_model.as_deref(), Some("claude-opus-4-8"));
        assert_eq!(
            billed.sub_usage,
            vec![crate::tui::SubUsage {
                model: Some("claude-fable-5".into()),
                tokens: TokenCounts {
                    missing: Default::default(),
                    input: 535,
                    output: 0,
                    cache_read: None,
                    cache_creation: None,
                    cache_creation_extended: None,
                    web_search_requests: None,
                },
                price_class: crate::pricing::PriceClass::STANDARD,
            }]
        );
        // An ordinary response keeps its attribution.
        assert_eq!(
            usage_from_json_body(
                br#"{"model":"claude-opus-5-5","usage":{"input_tokens":1,"output_tokens":1}}"#
            )
            .served_model,
            None
        );
    }

    /// The refresh-death message must carry the upstream reason, and must call
    /// out the one reason that is NOT "your login expired": a token the
    /// provider no longer knows (or has revoked) is what a second process
    /// rotating the same refresh-token family produces — the shared-host zombie
    /// daemon (2026-09-10..21), where re-logging in would have fixed nothing.
    #[test]
    fn refresh_death_detail_quotes_upstream_reason_and_flags_rotation() {
        let anthropic = r#"{"error": "invalid_grant", "error_description": "Refresh token not found or invalid"}"#;
        let detail = refresh_death_detail(&StatusCode::BAD_REQUEST, anthropic);
        assert!(
            detail.contains("invalid_grant: Refresh token not found or invalid"),
            "{detail}"
        );
        assert!(detail.starts_with("400 "), "{detail}");
        assert!(detail.contains("rotated elsewhere"), "{detail}");

        // grok phrases the same situation as "revoked".
        let grok =
            r#"{"error":"invalid_grant","error_description":"Refresh token has been revoked"}"#;
        let detail = refresh_death_detail(&StatusCode::BAD_REQUEST, grok);
        assert!(
            detail.contains("Refresh token has been revoked"),
            "{detail}"
        );
        assert!(detail.contains("rotated elsewhere"), "{detail}");
    }

    /// A STRUCTURED reason is still upstream-authored text headed for the
    /// activity log: a token echoed back inside `error_description` must be
    /// masked exactly as it would be in a raw body (review M1).
    #[test]
    fn refresh_death_detail_masks_credentials_inside_structured_fields() {
        let body = r#"{"error":"invalid_grant","error_description":"token sk-ant-oat01-abcdefghijklmnopqrstuvwxyz0123456789 rejected; header was Bearer eyJhbGciOiJSUzI1NiJ9SECRETSECRETSECRET"}"#;
        let detail = refresh_death_detail(&StatusCode::BAD_REQUEST, body);
        assert!(!detail.contains("abcdefghijklmnopqrstuvwxyz"), "{detail}");
        assert!(!detail.contains("SECRETSECRET"), "{detail}");
        assert!(detail.contains("invalid_grant"), "{detail}");
        assert!(
            detail.contains("sk-ant-"),
            "prefix kept for recognition: {detail}"
        );
    }

    /// Newlines in a structured field would break the one-line TUI log row
    /// (and let an upstream forge a second "log line"); collapse them.
    #[test]
    fn refresh_death_detail_collapses_newlines_in_structured_fields() {
        let body = "{\"error\":\"invalid_grant\",\"error_description\":\"line one\\n\\nline   two\\r\\nline three\"}";
        let detail = refresh_death_detail(&StatusCode::BAD_REQUEST, body);
        assert_eq!(detail, "400 invalid_grant: line one line two line three");
    }

    /// An oversized `error_description` is bounded like a raw body — the
    /// status prefix, the limit, and one ellipsis, no more.
    #[test]
    fn refresh_death_detail_bounds_an_oversized_structured_reason() {
        let long = "x".repeat(RAW_DETAIL_LIMIT * 3);
        let body = format!(r#"{{"error":"invalid_grant","error_description":"{long}"}}"#);
        let detail = refresh_death_detail(&StatusCode::BAD_REQUEST, &body);
        assert!(detail.ends_with('…'), "{detail}");
        assert!(
            detail.chars().count() <= 4 + RAW_DETAIL_LIMIT + 1,
            "{} chars: {detail}",
            detail.chars().count()
        );
    }

    /// "revoked" is ambiguous (rotation OR an upstream grant revocation), so
    /// its hint names both instead of asserting rotation.
    #[test]
    fn refresh_death_detail_softens_the_hint_for_revoked() {
        let body =
            r#"{"error":"invalid_grant","error_description":"Refresh token has been revoked"}"#;
        let detail = refresh_death_detail(&StatusCode::BAD_REQUEST, body);
        assert!(detail.contains("revoked upstream"), "{detail}");
        assert!(detail.contains("rotated elsewhere"), "{detail}");
    }

    /// A merely EXPIRED token is an ordinary re-login — no rotation hint, or
    /// the hint stops meaning anything.
    #[test]
    fn refresh_death_detail_omits_the_hint_for_a_plain_expiry() {
        let body = r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#;
        let detail = refresh_death_detail(&StatusCode::BAD_REQUEST, body);
        assert_eq!(detail, "400 invalid_grant: Refresh token expired");
    }

    /// A provider incident answers HTML, not JSON: quote what we got (one
    /// line, bounded) instead of losing the reason or panicking.
    #[test]
    fn refresh_death_detail_falls_back_to_a_truncated_raw_body() {
        let body = format!(
            "<html>\n  <body>{}</body>\n</html>",
            "gateway error ".repeat(40)
        );
        let detail = refresh_death_detail(&StatusCode::BAD_GATEWAY, &body);
        assert!(
            detail.starts_with("502 <html> <body>gateway error"),
            "{detail}"
        );
        assert!(!detail.contains('\n'), "collapsed to one line: {detail}");
        assert!(
            detail.chars().count() <= 4 + RAW_DETAIL_LIMIT + 1,
            "{detail}"
        );
        assert!(!detail.contains("rotated elsewhere"), "{detail}");

        // Degenerate bodies stay printable rather than trailing a bare status.
        assert_eq!(
            refresh_death_detail(&StatusCode::BAD_REQUEST, ""),
            "400 no upstream detail"
        );
        // A multi-byte body must be cut on a char boundary, not a byte one.
        let wide = "한".repeat(200);
        let detail = refresh_death_detail(&StatusCode::BAD_REQUEST, &wide);
        assert!(
            detail.chars().count() <= 4 + RAW_DETAIL_LIMIT + 1,
            "{detail}"
        );
    }

    /// The Claude Code → gemini gate fires for a `claude-cli/` client routed
    /// to the gemini group on ANY method and path — `/v1/messages`, its
    /// `count_tokens`, the Responses ingress, a GET — and ONLY then: Codex,
    /// Antigravity and UA-less clients pass, and so does every other group.
    #[test]
    fn refuses_claude_code_gemini_truth_table() {
        let ua = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::USER_AGENT, HeaderValue::from_static(value));
            headers
        };
        let sdk_cli = ua("claude-cli/2.1.300 (external, sdk-cli)");
        let cli = ua("claude-cli/2.1.300 (external, cli)");
        let codex = ua("codex_cli_rs/0.50.0 (Mac OS 26.0.0; arm64)");
        let antigravity = ua("antigravity/hub/1.0");
        let none = HeaderMap::new();
        let gemini = Some(BackendGroup::Gemini);

        assert!(refuses_claude_code_gemini(gemini, &sdk_cli));
        assert!(refuses_claude_code_gemini(gemini, &cli));

        assert!(!refuses_claude_code_gemini(gemini, &codex));
        assert!(!refuses_claude_code_gemini(gemini, &antigravity));
        assert!(!refuses_claude_code_gemini(gemini, &none));
        for group in [
            None,
            Some(BackendGroup::Claude),
            Some(BackendGroup::Codex),
            Some(BackendGroup::Grok),
            Some(BackendGroup::OpenRouter),
        ] {
            assert!(!refuses_claude_code_gemini(group, &sdk_cli), "{group:?}");
        }

        // The request-level check ignores the endpoint: every method/path a
        // `claude-cli/` client can land on gemini with is refused.
        for (method, path) in [
            (Method::POST, "/v1/messages?beta=true"),
            (Method::POST, "/v1/messages/count_tokens?beta=true"),
            (Method::POST, "/v1/responses"),
            (Method::GET, "/v1/messages"),
            (Method::GET, "/v1/models"),
        ] {
            let mut ctx = ctx_for_group("gemini", BackendGroup::Gemini);
            ctx.method = method.clone();
            ctx.path_query = path.to_string();
            ctx.headers = sdk_cli.clone();
            assert!(ctx.is_claude_code_gemini(gemini), "{method} {path}");
            ctx.headers = codex.clone();
            assert!(!ctx.is_claude_code_gemini(gemini), "{method} {path}");
            ctx.headers = sdk_cli.clone();
            assert!(
                !ctx.is_claude_code_gemini(Some(BackendGroup::Claude)),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn redacted_header_pairs_hide_credentials_keep_names() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.insert("x-api-key", HeaderValue::from_static("sk-secret"));
        headers.insert("authorization", HeaderValue::from_static("Bearer tok"));
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        let pairs = redacted_header_pairs(&headers);
        let get = |n: &str| {
            pairs
                .iter()
                .find(|(name, _)| name == n)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("content-type"), Some("application/json"));
        assert_eq!(get("anthropic-version"), Some("2023-06-01"));
        // Credential VALUES never reach the record; the names stay visible.
        assert_eq!(get("x-api-key"), Some("•••redacted"));
        assert_eq!(get("authorization"), Some("•••redacted"));
        // The name heuristic fails SAFE on credential headers llmux does not
        // (yet) receive — no silent persistence when a new backend shows up.
        let mut extra = HeaderMap::new();
        extra.insert("x-goog-api-key", HeaderValue::from_static("g-secret"));
        extra.insert("x-amz-security-token", HeaderValue::from_static("a-tok"));
        extra.insert("x-auth-token", HeaderValue::from_static("t"));
        extra.insert("request-id", HeaderValue::from_static("req_1"));
        let extra_pairs = redacted_header_pairs(&extra);
        let get2 = |n: &str| {
            extra_pairs
                .iter()
                .find(|(name, _)| name == n)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get2("x-goog-api-key"), Some("•••redacted"));
        assert_eq!(get2("x-amz-security-token"), Some("•••redacted"));
        assert_eq!(get2("x-auth-token"), Some("•••redacted"));
        assert_eq!(
            get2("request-id"),
            Some("req_1"),
            "benign names stay visible"
        );
        assert!(pairs
            .iter()
            .all(|(_, v)| !v.contains("secret") && !v.contains("tok")));
    }
    use crate::config::{AccountConfig, Config};
    use crate::proxy::server::AppState;
    use crate::scheduler::AccountPool;

    // ---- pure unit tests ----

    fn grok_account(name: &str, token: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Grok {
                subject: format!("sub-{name}"),
                access_token: token.to_string(),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: far_future_ms(),
                token_endpoint: "https://auth.x.ai/token".to_string(),
                last_refresh_ms: None,
            },
        }
    }

    fn ctx_for_group(model: &str, group: BackendGroup) -> ForwardContext {
        ForwardContext {
            endpoint_origin: crate::tui::Endpoint::Anthropic,
            native: None,
            ingress_body: Bytes::new(),
            native_account: None,
            native_upstream: None,
            method: Method::POST,
            path_query: "/v1/messages".to_string(),
            headers: HeaderMap::new(),
            body: Bytes::from(format!(r#"{{"model":"{model}","messages":[]}}"#)),
            codex_effort_body: std::sync::OnceLock::new(),
            request_id: 0,
            log_enabled: false,
            sections: Vec::new(),
            activity_id: 0,
            started: std::time::Instant::now(),
            dispatched: Some(std::time::Instant::now()),
            model: Some(model.to_string()),
            user_id: None,
            codex_session_id: None,
            kind: None,
            excerpt: None,
            tenant: None,
            group: Some(group),
            served_by: None,
            served_pool: None,
            superseded_float: false,
            compatibility: None,
            auto_classifier: None,
            gemini_converter: None,
            reasoning: None,
        }
    }

    #[test]
    fn relay_capture_keeps_original_input_and_served_attribution_separate() {
        let mut state = test_state("http://127.0.0.1:9", vec![]);
        state.raw_io_path = Some("unused.jsonl".into());
        let mut ctx = ctx_for_group("or-free", BackendGroup::Claude);
        ctx.served_by = Some(BackendGroup::OpenRouter);
        ctx.tenant = Some("client-a".into());
        ctx.user_id = Some("user-b".into());
        ctx.request_id = 11;
        ctx.activity_id = 42;
        ctx.dispatched = None;
        ctx.log_enabled = true;
        ctx.log("request".into());
        ctx.ingress_body = Bytes::from_static(br#"{"model":"or-free","stream":true}"#);
        ctx.headers
            .insert("x-api-key", HeaderValue::from_static("test-only"));

        let relay = ctx.take_relay_capture(&state, &AccountId("test".into()));
        assert!(ctx.sections.is_empty());
        assert!(relay.log_enabled);
        assert_eq!(relay.sections, ["request"]);
        assert_eq!((relay.request_id, relay.activity.activity_id), (11, 42));
        assert_eq!(relay.activity.dispatched, ctx.started);
        assert_eq!(relay.activity.tenant, ctx.tenant);
        assert_eq!(relay.activity.user_id, ctx.user_id);
        assert_eq!(relay.activity.meta.group.as_deref(), Some("openrouter"));
        assert_eq!(
            relay.activity.meta.model.as_deref(),
            Some("openrouter/free")
        );
        assert_eq!(relay.activity.context_model.as_deref(), Some("or-free"));
        assert_eq!(relay.raw_io_path, state.raw_io_path);
        assert_eq!(relay.raw_io_request, ctx.ingress_body);
        assert_eq!(
            relay.raw_io_req_headers,
            Some(vec![("x-api-key".into(), "•••redacted".into())])
        );
    }

    #[test]
    fn relay_capture_skips_raw_input_when_disabled_or_owned_by_native_ingress() {
        let mut state = test_state("http://127.0.0.1:9", vec![]);
        state.raw_io_path = Some("unused.jsonl".into());
        let mut ctx = ctx_for_group("or-free", BackendGroup::OpenRouter);
        ctx.served_by = Some(BackendGroup::OpenRouter);
        ctx.ingress_body = ctx.body.clone();
        ctx.headers.insert(
            crate::catalog::CODEX_WINDOWS_HEADER,
            HeaderValue::from_static("or-free=100000"),
        );
        let no_raw_input = |relay: &RelayCapture| {
            assert!(relay.raw_io_path.is_none());
            assert!(relay.raw_io_request.is_empty());
            assert!(relay.raw_io_req_headers.is_none());
        };
        state
            .settings_live
            .raw_io_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        no_raw_input(&ctx.take_relay_capture(&state, &AccountId("test".into())));

        state
            .settings_live
            .raw_io_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        ctx.native = Some(ingress::NativeInput::Responses(serde_json::json!({})));
        ctx.endpoint_origin = crate::tui::Endpoint::OpenAi;
        ctx.path_query = "/v1/responses".into();
        ctx.codex_session_id = Some("picker-thread".into());
        ctx.dispatched = Some(ctx.started + Duration::from_millis(10));
        let relay = ctx.take_relay_capture(&state, &AccountId("test".into()));
        no_raw_input(&relay);
        assert_eq!(relay.activity.endpoint_origin, crate::tui::Endpoint::OpenAi);
        assert_eq!(relay.activity.path, ctx.path_query);
        assert_eq!(relay.activity.codex_session_id, ctx.codex_session_id);
        assert_eq!(relay.activity.codex_context_window, Some(100_000));
        assert_eq!(Some(relay.activity.dispatched), ctx.dispatched);
    }

    #[test]
    fn picker_windows_require_matching_served_rows_and_respect_alternate_caps() {
        use BackendGroup::*;
        // The alias moves with every model sweep; the picker names its owner.
        let (opus, ..) = crate::catalog::CLAUDE_MODELS
            .iter()
            .find(|(_, aliases, ..)| aliases.contains(&"opus"))
            .unwrap();
        let windows = format!("gpt-6.3-astra=272000,gpt-6.3-astra[1m]=600000,gpt-6.2-sol[1m]=400000,grok-4.7=200000,grok-4.6=500001,{opus}=200000,gemini-4-neon-high=200000,or-free=100000");
        for (group, requested, served, expected) in [
            (Codex, "gpt-6.3[1m]", "gpt-6.3-astra", Some(600000)),
            (Codex, "gpt-unknown[1m]", "gpt-6.3-astra", None),
            (Codex, "sol[1m]", "gpt-6.2-sol", Some(400000)),
            (Grok, "grok-4.7", "grok-4.7", Some(200000)),
            (Grok, "grok-4.6", "grok-4.6", None),
            (Grok, "gpt-6.3-astra", "grok-4.7", None),
            (Claude, "opus", "opus", Some(200000)),
            (Gemini, "neon", "gemini-4-neon-high", Some(200000)),
            (OpenRouter, "or-free", "openrouter/free", Some(100000)),
        ] {
            let mut ctx = ctx_for_group(requested, group);
            ctx.served_by = Some(group);
            ctx.headers.insert(
                crate::catalog::CODEX_WINDOWS_HEADER,
                HeaderValue::from_str(&windows).unwrap(),
            );
            let variant = ctx.context_model(Some(served));
            assert_eq!(ctx.picker_window(Some(served), variant.as_deref()), None);
            ctx.native = Some(ingress::NativeInput::Responses(serde_json::json!({})));
            assert_eq!(
                ctx.picker_window(Some(served), variant.as_deref()),
                expected,
                "{requested}"
            );
        }
    }

    #[test]
    fn picker_sessions_are_tenant_scoped_and_reject_duplicate_ids() {
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::catalog::CODEX_WINDOWS_HEADER,
            HeaderValue::from_static("gpt-6.3-astra=272000"),
        );
        let id = HeaderValue::from_static("12345678-1234-5678-9234-567812345678");
        headers.insert("thread-id", id.clone());
        let a = picker_session(&headers, Some("a")).unwrap();
        let b = picker_session(&headers, Some("b")).unwrap();
        assert_eq!((a.len(), b.len()), (36, 36));
        assert_ne!(a, b);
        assert!(picker_session(&headers, None).is_none());
        headers.append("thread-id", id);
        assert!(picker_session(&headers, Some("a")).is_none());
    }

    // ---- #349: x-llmux-effort reaches the codex body only ----
    #[test]
    fn effort_header_sets_the_codex_body_and_leaves_the_client_body_alone() {
        let mut ctx = ctx_for_group("gpt-6.3-astra[1m]", BackendGroup::Codex);
        ctx.headers.insert(
            crate::provider::codex::EFFORT_HEADER,
            http::HeaderValue::from_static("persistent"),
        );
        let codex: serde_json::Value =
            serde_json::from_slice(ctx.codex_body()).expect("codex body is json");
        assert_eq!(codex["output_config"]["effort"], "persistent");
        // `body` is what every other backend (anthropic passthrough, grok,
        // gemini, openrouter) reads: the header never rewrites it.
        let client: serde_json::Value = serde_json::from_slice(&ctx.body).expect("json");
        assert!(client.get("output_config").is_none());
        // Activity and the wire read the same body: the recorded effort is the
        // one that goes up (as `disabled`).
        let codex_provider = crate::provider::codex::CodexProvider::new("http://codex.invalid");
        let (_, effort, _) = codex_provider.request_meta(ctx.codex_body());
        assert_eq!(effort.as_deref(), Some("persistent"));
        let credential = AccountCredential::Codex {
            account_id: "acct".into(),
            access_token: "at".into(),
            refresh_token: "rt".into(),
            expires_at_ms: u64::MAX,
            last_refresh_ms: None,
        };
        let (request, _) = codex_provider
            .build_request(ctx.codex_body(), &credential)
            .expect("build");
        let wire: serde_json::Value = serde_json::from_slice(&request.body).expect("json");
        assert_eq!(wire["reasoning"]["effort"], "disabled");
    }

    fn header_persistent() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::provider::codex::EFFORT_HEADER,
            http::HeaderValue::from_static("persistent"),
        );
        headers
    }

    #[test]
    fn effort_header_skips_native_ingress_and_llmux_internal_requests() {
        let headers = header_persistent();
        let main = Bytes::from_static(
            br#"{"model":"gpt-6.3-astra","output_config":{"effort":"low"},"tools":[{"name":"Bash","input_schema":{}}],"messages":[{"role":"user","content":"go"}]}"#,
        );
        assert!(effort_header_body(&headers, &main, false, "main").is_some());
        // No header, or a non-Messages ingress (a native client's metadata summary).
        assert!(effort_header_body(&HeaderMap::new(), &main, false, "main").is_none());
        assert!(effort_header_body(&headers, &main, true, "main").is_none());
        // A title, and a helper turn (subagent / compaction), keep their own effort.
        let title = serde_json::json!({
            "model": "gpt-6.3-astra",
            "system": [{"type": "text", "text": super::super::internal_requests::TITLE_SYSTEM}],
            "messages": [{"role": "user", "content": "x"}],
        })
        .to_string();
        assert!(effort_header_body(&headers, &Bytes::from(title), false, "title").is_none());
        let compact = Bytes::from_static(
            br#"{"model":"gpt-6.3-astra","messages":[{"role":"user","content":"summarize"}]}"#,
        );
        assert!(effort_header_body(&headers, &compact, false, "compact").is_none());
    }

    #[test]
    fn llmux_effort_and_picker_headers_are_not_sent_on_to_other_backends() {
        let mut headers = header_persistent();
        headers.insert(
            crate::catalog::CODEX_WINDOWS_HEADER,
            HeaderValue::from_static("gpt-6.3-astra[1m]=600000"),
        );
        strip_hop_by_hop(&mut headers);
        assert!(headers.get(crate::provider::codex::EFFORT_HEADER).is_none());
        assert!(headers.get(crate::catalog::CODEX_WINDOWS_HEADER).is_none());
    }

    // ---- C9: grok free-usage-exhausted marker ----
    #[test]
    fn c9_free_usage_marker_matches_code_and_message_forms() {
        assert!(grok_free_usage_exhausted(
            r#"{"code":"subscription:free-usage-exhausted"}"#
        ));
        assert!(grok_free_usage_exhausted(
            "You have exhausted your included free usage."
        ));
        assert!(grok_free_usage_exhausted("FREE-USAGE-EXHAUSTED"));
        assert!(!grok_free_usage_exhausted("rate limited, slow down"));
        assert_eq!(GROK_FREE_USAGE_COOLDOWN, Duration::from_secs(86_400));
    }

    #[test]
    fn c9_marker_survives_the_real_condense_chain() {
        // The live path matches on `upstream_error_detail`'s CONDENSED
        // output, not the raw body — the xAI shape's string-valued `error`
        // must survive condensation (live receipt 7, 2026-07-14: it did
        // not, and the 24h park was unreachable).
        let xai_429 = br#"{"code":"subscription:free-usage-exhausted","error":"You have exhausted your included free usage. Usage resets over a rolling 24-hour window."}"#;
        let detail = condense_error_body(xai_429);
        assert!(
            detail.contains("free-usage-exhausted") && detail.contains("included free usage"),
            "condensed detail keeps the marker: {detail}"
        );
        assert!(grok_free_usage_exhausted(&detail));
        // Anthropic/codex object shape unchanged.
        let anthropic = br#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#;
        assert_eq!(
            condense_error_body(anthropic),
            "rate_limit_error: slow down"
        );
    }

    #[test]
    fn serving_meta_matches_at_route_and_finish_including_fallback_and_overrides() {
        use crate::proxy::auto_classifier::Target;
        use crate::proxy::internal_requests::{route, Task};
        use BackendGroup::{Claude, Codex, Grok, OpenRouter};

        let state = test_state("http://127.0.0.1:9", vec![]);
        let mut shape = state.codex.shape();
        shape.model = "gpt-5.5".into();
        shape.effort = Some("max".into());
        shape.fast = true;
        state.codex.set_shape(shape);
        let fields = |m: FinishedMeta| (m.group, m.model, m.effort, m.fast);
        for (model, served, upstream, effort, fast) in [
            ("opus", Codex, "gpt-5.5", "xhigh", true),
            ("luna[1M]", Codex, "gpt-6-luna", "max", true),
            ("grok-4.5[1m]", Grok, "grok-4.5", "low", false),
            ("or", OpenRouter, state.openrouter.model(), "low", false),
        ] {
            let mut ctx = ctx_for_group(model, Claude);
            ctx.body =
                format!(r#"{{"model":"{model}","output_config":{{"effort":"low"}}}}"#).into();
            let routed = ctx.routed_meta(&state, served);
            assert_eq!(routed.group.as_deref(), Some(served.as_str()));
            assert_eq!(routed.model.as_deref(), Some(upstream));
            assert_eq!(routed.effort.as_deref(), Some(effort));
            assert_eq!(routed.fast, fast);
            ctx.served_by = Some(served);
            assert_eq!(fields(ctx.finished_meta(&state)), fields(routed));
        }
        for target in [
            Target::codex("luna", Some("medium".into())),
            Target::grok("grok-4.5", Some("medium".into())),
        ] {
            let group = target.group();
            let mut ctx = ctx_for_group("opus", group);
            let early = ctx.finished_meta(&state);
            assert_eq!(early.model.as_deref(), Some("opus"));
            assert!(!early.fast);
            ctx.auto_classifier =
                Some(route(&serde_json::json!({}), Task::Helper, target).unwrap());
            let routed = ctx.routed_meta(&state, group);
            assert_eq!(routed.effort.as_deref(), Some("medium"));
            assert!(!routed.fast);
            let expected = fields(routed);
            assert_eq!(fields(ctx.finished_meta(&state)), expected, "before lease");
            ctx.served_by = Some(group);
            assert_eq!(fields(ctx.finished_meta(&state)), expected);
        }
    }

    /// Codex parity (`request_meta_records_gpt_6_astra_for_every_alias_form`):
    /// the activity log books a gemini request under the RESOLVED upstream
    /// id for every alias form, since pricing keys off that string.
    #[test]
    fn gemini_finished_meta_records_the_upstream_id_for_every_alias_form() {
        let state = test_state("http://127.0.0.1:9", vec![oauth_account("a", "at-a")]);
        for (model, upstream) in [
            ("argon", "gemini-4-argon-high"),
            ("gemini-4-argon[1m]", "gemini-4-argon-high"),
            ("neon", "gemini-4-neon-high"),
            ("hydrogen[1m]", "gemini-4-hydrogen-high"),
            ("gemini-4-carbon-low", "gemini-4-carbon-low"),
            ("gemini", "gemini-helium-high"),
            ("gemini-3.8-flash-high[1m]", "gemini-3.8-flash-high"),
            ("gemini-3.8-flash-low[1m]", "gemini-3.8-flash-low"),
        ] {
            let mut ctx = ctx_for_group(model, BackendGroup::Gemini);
            ctx.served_by = Some(BackendGroup::Gemini);
            let meta = ctx.finished_meta(&state);
            assert_eq!(meta.group.as_deref(), Some("gemini"), "{model}");
            assert_eq!(meta.model.as_deref(), Some(upstream), "{model}");
            assert_eq!(meta.effort, None, "{model}: the level is in the id");
        }
    }

    /// Since 2026-10-23 a superseded claude id on a request that FLOATS is
    /// served by its family alias's owner, and accounting does not float it
    /// (history keeps Haiku 4.5), so the record written now must name the
    /// served id — in the in-flight row (`routed_meta`) and the finished one
    /// alike. A request that does not float reached Haiku 4.5 and keeps the
    /// inbound id; every other model keeps the inbound string as before — an
    /// alias stays the alias.
    #[test]
    fn claude_meta_records_the_served_id_only_for_a_floated_superseded_id() {
        let state = test_state("http://127.0.0.1:9", vec![oauth_account("a", "at-a")]);
        for (inbound, floated, not_floated) in [
            (
                "claude-haiku-4-5-20251001",
                "claude-haiku-5-5",
                "claude-haiku-4-5-20251001",
            ),
            ("claude-haiku-4-5", "claude-haiku-5-5", "claude-haiku-4-5"),
            (
                "claude-haiku-4-5[1m]",
                "claude-haiku-5-5",
                "claude-haiku-4-5[1m]",
            ),
            ("opus", "opus", "opus"),
            ("haiku", "haiku", "haiku"),
            (
                "claude-opus-4-8[1m]",
                "claude-opus-4-8[1m]",
                "claude-opus-4-8[1m]",
            ),
            ("claude-haiku-5-5", "claude-haiku-5-5", "claude-haiku-5-5"),
        ] {
            for (superseded_float, recorded) in [(true, floated), (false, not_floated)] {
                let label = format!("{inbound} float={superseded_float}");
                // Served by the claude group: in-flight and finished agree…
                let mut ctx = ctx_for_group(inbound, BackendGroup::Claude);
                ctx.superseded_float = superseded_float;
                let routed = ctx.routed_meta(&state, BackendGroup::Claude);
                assert_eq!(routed.group.as_deref(), Some("claude"), "{label}");
                assert_eq!(routed.model.as_deref(), Some(recorded), "routed {label}");
                ctx.served_by = Some(BackendGroup::Claude);
                let meta = ctx.finished_meta(&state);
                assert_eq!(meta.group.as_deref(), Some("claude"), "{label}");
                assert_eq!(meta.model.as_deref(), Some(recorded), "{label}");
                // …and an early failure classified to it names the same model.
                let mut early = ctx_for_group(inbound, BackendGroup::Claude);
                early.superseded_float = superseded_float;
                let meta = early.finished_meta(&state);
                assert_eq!(meta.model.as_deref(), Some(recorded), "early {label}");
            }
        }
        // A non-claude early failure keeps the inbound string untouched.
        let mut ctx = ctx_for_group("claude-haiku-4-5-20251001", BackendGroup::Codex);
        ctx.superseded_float = true;
        assert_eq!(
            ctx.finished_meta(&state).model.as_deref(),
            Some("claude-haiku-4-5-20251001")
        );
    }

    /// A gemini 429 body in the captured Cloud Code shape (CLIProxyAPI
    /// `antigravity_executor_credits.go:226-282`): `details[]` carries an
    /// optional `RetryInfo` and an `ErrorInfo` reason.
    fn gemini_429_body(retry_delay: Option<&str>, reason: &str) -> String {
        let mut details = Vec::new();
        if let Some(delay) = retry_delay {
            details.push(serde_json::json!({
                "@type": "type.googleapis.com/google.rpc.RetryInfo",
                "retryDelay": delay,
            }));
        }
        details.push(serde_json::json!({
            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
            "reason": reason,
            "domain": "cloudcode-pa.googleapis.com",
        }));
        serde_json::json!({"error": {
            "code": 429,
            "status": "RESOURCE_EXHAUSTED",
            "message": "Resource has been exhausted.",
            "details": details,
        }})
        .to_string()
    }

    // ---- G13: gemini 429 RetryInfo → retry-after ----
    #[test]
    fn g13_gemini_retry_delay_rounds_up_to_whole_seconds() {
        let body = gemini_429_body(Some("3.2s"), "RATE_LIMIT_EXCEEDED");
        assert_eq!(gemini_retry_after(&body), Some(Duration::from_secs(4)));
        let body = gemini_429_body(Some("0.2s"), "RATE_LIMIT_EXCEEDED");
        assert_eq!(gemini_retry_after(&body), Some(Duration::from_secs(1)));
        let body = gemini_429_body(Some("60s"), "QUOTA_EXHAUSTED");
        assert_eq!(
            gemini_retry_after(&body),
            Some(Duration::from_secs(60)),
            "a stated delay wins over the quota estimate"
        );
        // A one-element array of the RPC object parses the same.
        let wrapped = format!("[{}]", gemini_429_body(Some("2s"), "RATE_LIMIT_EXCEEDED"));
        assert_eq!(gemini_retry_after(&wrapped), Some(Duration::from_secs(2)));
        // ErrorInfo.metadata.quotaResetDelay is the reference's fallback.
        let reset = serde_json::json!({"error": {"code": 429, "details": [{
            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
            "reason": "QUOTA_EXHAUSTED",
            "metadata": {"quotaResetDelay": "1h2m3.5s"},
        }]}})
        .to_string();
        assert_eq!(gemini_retry_after(&reset), Some(Duration::from_secs(3_724)));
    }

    // ---- G13b: quota exhausted without a delay → estimated park ----
    #[test]
    fn g13b_gemini_quota_exhausted_without_delay_parks_estimated_hour() {
        let body = gemini_429_body(None, "QUOTA_EXHAUSTED");
        assert_eq!(gemini_retry_after(&body), Some(GEMINI_QUOTA_COOLDOWN));
        assert_eq!(gemini_stated_delay(&body), None, "no stated delay");
        assert_eq!(GEMINI_QUOTA_COOLDOWN, Duration::from_secs(3_600));
        // RATE_LIMIT_EXCEEDED without a delay: the ordinary no-retry-after
        // path, never a fabricated wait.
        let body = gemini_429_body(None, "RATE_LIMIT_EXCEEDED");
        assert_eq!(gemini_retry_after(&body), None);
        // Non-JSON / unrelated bodies carry no wait either.
        assert_eq!(gemini_retry_after("<html>busy</html>"), None);
        assert_eq!(gemini_retry_after(""), None);
        // An unparseable delay is not a delay.
        let body = gemini_429_body(Some("soon"), "RATE_LIMIT_EXCEEDED");
        assert_eq!(gemini_retry_after(&body), None);
    }

    #[test]
    fn google_duration_forms_round_up_and_reject_garbage() {
        assert_eq!(parse_google_duration("3s"), Some(Duration::from_secs(3)));
        assert_eq!(
            parse_google_duration("3.000000001s"),
            Some(Duration::from_secs(4))
        );
        assert_eq!(parse_google_duration("250ms"), Some(Duration::from_secs(1)));
        assert_eq!(
            parse_google_duration("1m30s"),
            Some(Duration::from_secs(90))
        );
        assert_eq!(
            parse_google_duration(" 2h "),
            Some(Duration::from_secs(7_200))
        );
        for bad in ["", "0s", "-3s", "3", "s", "3x", "1.2.3s"] {
            assert_eq!(parse_google_duration(bad), None, "{bad:?}");
        }
    }

    // ---- G14: gemini 403 ToS marker ----
    #[test]
    fn g14_gemini_tos_markers_match_and_plain_403_does_not() {
        assert!(gemini_tos_suspended(
            br#"{"error":{"code":403,"message":"This service has been disabled in this account for violation of Terms of Service.","status":"PERMISSION_DENIED"}}"#
        ));
        assert!(gemini_tos_suspended(
            br#"{"error":{"reason":"TOS_VIOLATION"}}"#
        ));
        assert!(gemini_tos_suspended(b"account SUSPENDED"));
        assert!(!gemini_tos_suspended(
            br#"{"error":{"code":403,"message":"The caller does not have permission","status":"PERMISSION_DENIED"}}"#
        ));
        assert!(GEMINI_TOS_MESSAGE.contains("(ToS); appeal before re-enabling"));
    }

    // ---- C2b: on_empty_group fallback fixed order + parked ≠ empty ----
    #[test]
    fn c2b_empty_grok_group_falls_back_in_fixed_order() {
        // fallback configured, grok group EMPTY, claude + codex configured →
        // Claude wins (first in the fixed order).
        let mut config = Config {
            accounts: vec![oauth_account("a", "at-a")],
            ..Default::default()
        };
        config.routing.on_empty_group = "fallback".to_string();
        config.proxy.idle_probe.enabled = false;
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = None;
        state.activity_log_path = None;
        state.raw_io_path = None;
        let ctx = ctx_for_group("grok-4.5", BackendGroup::Grok);
        let snapshot = state.pool.snapshot();
        let resolved =
            resolve_group(&state, &ctx, &snapshot, &[PoolId::shared()]).expect("fallback resolves");
        assert_eq!(
            resolved,
            Some(BackendGroup::Claude),
            "fixed order: Claude first"
        );
    }

    #[test]
    fn c2b_empty_grok_group_errors_without_fallback() {
        let mut config = Config {
            accounts: vec![oauth_account("a", "at-a")],
            ..Default::default()
        };
        config.routing.on_empty_group = "error".to_string();
        config.proxy.idle_probe.enabled = false;
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = None;
        state.activity_log_path = None;
        state.raw_io_path = None;
        let ctx = ctx_for_group("grok-4.5", BackendGroup::Grok);
        let snapshot = state.pool.snapshot();
        assert!(
            resolve_group(&state, &ctx, &snapshot, &[PoolId::shared()]).is_err(),
            "on_empty_group=error → 404"
        );
    }

    #[test]
    fn c2b_configured_grok_group_resolves_even_if_all_parked() {
        // A grok account EXISTS → the group is not empty; resolve_group
        // returns Grok regardless of park/limit state (parked ≠ empty —
        // in-group all-limited behavior applies downstream, spec §R5).
        let config = Config {
            accounts: vec![oauth_account("a", "at-a"), grok_account("g", "at-g")],
            ..Default::default()
        };
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = None;
        state.activity_log_path = None;
        state.raw_io_path = None;
        state.pool.record_429_classified(
            &AccountId("g".into()),
            Some(Duration::from_secs(86_400)),
            Some("grok-4.5"),
            SystemTime::now(),
        );
        let ctx = ctx_for_group("grok-4.5", BackendGroup::Grok);
        let snapshot = state.pool.snapshot();
        let resolved =
            resolve_group(&state, &ctx, &snapshot, &[PoolId::shared()]).expect("resolves");
        assert_eq!(
            resolved,
            Some(BackendGroup::Grok),
            "parked but configured stays in-group"
        );
    }

    #[test]
    fn claude_effort_prefers_output_config_then_thinking_budget() {
        // The raw output_config.effort string is recorded verbatim.
        assert_eq!(
            claude_effort(br#"{"output_config":{"effort":"low"},"messages":[]}"#).as_deref(),
            Some("low")
        );
        assert_eq!(
            claude_effort(br#"{"output_config":{"effort":"max"}}"#).as_deref(),
            Some("max")
        );
        // Absent output_config → fall back to the extended-thinking budget.
        assert_eq!(
            claude_effort(br#"{"thinking":{"type":"enabled","budget_tokens":16000}}"#).as_deref(),
            Some("16k")
        );
        // output_config wins over a thinking block when both are present.
        assert_eq!(
            claude_effort(
                br#"{"output_config":{"effort":"high"},"thinking":{"type":"enabled","budget_tokens":16000}}"#
            )
            .as_deref(),
            Some("high")
        );
        // Neither present, empty effort, or non-JSON → absent.
        assert_eq!(claude_effort(br#"{"messages":[]}"#), None);
        assert_eq!(claude_effort(br#"{"output_config":{"effort":"  "}}"#), None);
        assert_eq!(claude_effort(b"not json"), None);
    }

    /// The Messages body a Codex / agy request becomes before the Agent SDK
    /// bridge sends it to Claude: the effort a Claude model lacks is mapped
    /// (`minimal` → `low`, `ultra` → `max`), a curated alias is resolved, and
    /// `none` turns thinking off — except on a model that cannot turn it off.
    fn shaped(body: serde_json::Value) -> serde_json::Value {
        let mut body = body;
        shape_claude_sdk_body(&mut body);
        body
    }

    /// Every model outside `claude_thinking_always_on` keeps the old mapping.
    /// Measured 2026-12-22 (PR #393): raw `disabled` is refused on Opus 5.5
    /// and Fable 5.2 too; that is a separate change, not made here.
    #[test]
    fn effort_none_turns_thinking_off_on_the_other_claude_models() {
        for model in [
            "claude-opus-5-5",
            "opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
        ] {
            let body = shaped(serde_json::json!({
                "model": model,
                "output_config": {"effort": "none"}
            }));
            assert_eq!(body["output_config"], serde_json::json!({}), "{model}");
            assert_eq!(
                body["thinking"],
                serde_json::json!({"type": "disabled"}),
                "{model}"
            );
            assert!(
                body.get("_llmux_thinking_always_on").is_none(),
                "{model}: no hint"
            );
        }
    }

    /// Sonnet 5.6 answers 400 ("Thinking can't be disabled") to `thinking:
    /// {type: "disabled"}`; Anthropic's migration guide replaces thinking off
    /// with adaptive thinking at `low` effort. So `none` becomes exactly that,
    /// for every spelling that reaches Sonnet 5.6 — the `sonnet` alias
    /// included, since it resolves first — and the body carries the hint the
    /// bridge reads for its own thinking-off default.
    #[test]
    fn effort_none_on_sonnet_5_6_is_adaptive_thinking_at_low_effort() {
        for (model, wire) in [
            ("sonnet", "claude-sonnet-5-6[1m]"),
            ("sonnet[1m]", "claude-sonnet-5-6[1m]"),
            ("claude-sonnet-5-6", "claude-sonnet-5-6"),
            ("claude-sonnet-5-6[1m]", "claude-sonnet-5-6[1m]"),
            ("claude-sonnet-5-6-20261221", "claude-sonnet-5-6-20261221"),
            // Opus 5.6 too: `between_tools` is refused on it as well
            // (measured 2026-12-22, PR #393).
            ("opus", "claude-opus-5-6[1m]"),
            ("claude-opus-5-6", "claude-opus-5-6"),
            ("claude-opus-5-6-20261221", "claude-opus-5-6-20261221"),
        ] {
            let body = shaped(serde_json::json!({
                "model": model,
                "output_config": {"effort": "none"}
            }));
            assert_eq!(body["model"], wire, "{model}");
            assert_eq!(
                body["output_config"],
                serde_json::json!({"effort": "low"}),
                "{model}"
            );
            assert_eq!(
                body["thinking"],
                serde_json::json!({"type": "adaptive"}),
                "{model}"
            );
            assert_eq!(body["_llmux_thinking_always_on"], true, "{model}");
        }
    }

    /// An explicit thinking off — `{type: "disabled"}` or `{type:
    /// "between_tools"}`, both 400 on Sonnet 5.6 — becomes adaptive thinking
    /// too, at `low` unless the body already names an effort other than
    /// `none`. Neither ingress produces these forms today (Responses maps
    /// only `reasoning.effort`; agy only ever asks for adaptive), so this
    /// guards the Messages body itself. Other models keep them.
    #[test]
    fn explicit_thinking_off_on_the_5_6_models_is_adaptive_thinking() {
        for off in ["disabled", "between_tools"] {
            for (model, wire, effort, sent) in [
                ("sonnet", "claude-sonnet-5-6[1m]", None, "low"),
                ("sonnet", "claude-sonnet-5-6[1m]", Some("none"), "low"),
                ("sonnet", "claude-sonnet-5-6[1m]", Some("high"), "high"),
                ("claude-opus-5-6", "claude-opus-5-6", None, "low"),
            ] {
                let mut body = serde_json::json!({
                    "model": model,
                    "thinking": {"type": off}
                });
                if let Some(effort) = effort {
                    body["output_config"] = serde_json::json!({"effort": effort});
                }
                let body = shaped(body);
                assert_eq!(body["model"], wire, "{off} {effort:?}");
                assert_eq!(
                    body["thinking"],
                    serde_json::json!({"type": "adaptive"}),
                    "{off} {effort:?}"
                );
                assert_eq!(body["output_config"]["effort"], sent, "{off} {effort:?}");
                assert_eq!(body["_llmux_thinking_always_on"], true, "{off} {effort:?}");
            }
            // Sonnet 5.5 accepts `between_tools` (measured 2026-12-22): the
            // other models are left as they came.
            let body = shaped(serde_json::json!({
                "model": "claude-sonnet-5-5",
                "thinking": {"type": off}
            }));
            assert_eq!(body["thinking"], serde_json::json!({"type": off}));
            assert!(body.get("output_config").is_none());
        }
        // Thinking already on is not touched.
        let body = shaped(serde_json::json!({
            "model": "claude-sonnet-5-6",
            "thinking": {"type": "adaptive"}
        }));
        assert_eq!(body["thinking"], serde_json::json!({"type": "adaptive"}));
        assert!(body.get("output_config").is_none());
    }

    /// `_llmux_thinking_always_on` is reserved: llmux alone decides it from
    /// the resolved model. A copy already in the body (a client's, or a
    /// stale one) is dropped first, so it can never switch the bridge's
    /// thinking-off default to adaptive on a model that accepts `disabled`,
    /// nor keep a wrong `false` on one that does not.
    #[test]
    fn the_thinking_hint_is_llmux_s_own_whatever_the_body_says() {
        for (model, effort, hint) in [
            ("claude-opus-5-5", None, true),
            ("claude-opus-5-5", Some("none"), true),
            ("opus-5-5", None, true),
            ("claude-haiku-5-5", None, true),
            ("claude-opus-5-5", None, false),
        ] {
            let mut body = serde_json::json!({
                "model": model,
                "_llmux_thinking_always_on": hint
            });
            if let Some(effort) = effort {
                body["output_config"] = serde_json::json!({"effort": effort});
            }
            let body = shaped(body);
            assert!(
                body.get("_llmux_thinking_always_on").is_none(),
                "{model} {effort:?} {hint}: the incoming hint is removed"
            );
        }
        let body = shaped(serde_json::json!({
            "model": "claude-sonnet-5-6",
            "_llmux_thinking_always_on": false
        }));
        assert_eq!(body["_llmux_thinking_always_on"], true, "llmux's own value");
        // `none` on Opus 5.5 with a forged hint still turns thinking off.
        let body = shaped(serde_json::json!({
            "model": "claude-opus-5-5",
            "output_config": {"effort": "none"},
            "_llmux_thinking_always_on": true
        }));
        assert_eq!(body["thinking"], serde_json::json!({"type": "disabled"}));
    }

    /// Any other effort on Sonnet 5.6 is left alone, but the hint still rides
    /// along: with no effort the bridge would otherwise default to thinking
    /// off. The effort mapping of the other levels is model-independent.
    #[test]
    fn sonnet_5_6_carries_the_hint_whatever_the_effort() {
        for (effort, sent) in [
            (Some("minimal"), Some("low")),
            (Some("high"), Some("high")),
            (Some("ultra"), Some("max")),
            (None, None),
        ] {
            let mut body = serde_json::json!({"model": "claude-sonnet-5-6"});
            if let Some(effort) = effort {
                body["output_config"] = serde_json::json!({"effort": effort});
            }
            let body = shaped(body);
            assert_eq!(
                body.pointer("/output_config/effort")
                    .and_then(serde_json::Value::as_str),
                sent,
                "{effort:?}"
            );
            assert!(body.get("thinking").is_none(), "{effort:?}");
            assert_eq!(body["_llmux_thinking_always_on"], true, "{effort:?}");
        }
        for (effort, sent) in [("minimal", "low"), ("ultra", "max"), ("medium", "medium")] {
            let body = shaped(serde_json::json!({
                "model": "claude-opus-5-5",
                "output_config": {"effort": effort}
            }));
            assert_eq!(body["output_config"]["effort"], sent, "{effort}");
            assert!(body.get("thinking").is_none(), "{effort}");
        }
    }

    fn oauth_credential(token: &str) -> AccountCredential {
        AccountCredential::Oauth {
            account_uuid: "uuid".into(),
            access_token: token.into(),
            refresh_token: "rt".into(),
            expires_at_ms: far_future_ms(),
            tier: None,
            last_refresh_ms: None,
            login_expires_at_ms: None,
        }
    }

    fn far_future_ms() -> u64 {
        (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis() as u64)
            + 3_600_000
    }

    /// `headers` as they leave for the Anthropic API.
    fn sent_headers(headers: HeaderMap, credential: &AccountCredential) -> HeaderMap {
        let req = ProviderRequest {
            method: Method::POST,
            path: "/v1/messages".into(),
            headers,
            body: Bytes::new(),
        };
        let provider = anthropic::AnthropicPassthrough::new("http://127.0.0.1:9");
        let sent = messages_request(&provider, req, credential);
        sent.expect("the credential fits the provider").headers
    }

    #[test]
    fn a_request_leaves_without_hop_by_hop_headers_and_client_auth() {
        let mut headers = HeaderMap::new();
        for name in HOP_BY_HOP_HEADERS {
            headers.insert(
                http::header::HeaderName::from_static(name),
                HeaderValue::from_static("x"),
            );
        }
        headers.insert("accept-encoding", HeaderValue::from_static("gzip"));
        headers.insert("content-length", HeaderValue::from_static("12"));
        headers.insert("x-api-key", HeaderValue::from_static("client-key"));
        headers.insert("authorization", HeaderValue::from_static("Bearer client"));
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert("content-type", HeaderValue::from_static("application/json"));

        let headers = sent_headers(headers, &oauth_credential("at-x"));

        for name in HOP_BY_HOP_HEADERS {
            assert!(headers.get(name).is_none(), "{name} must be stripped");
        }
        assert!(headers.get("accept-encoding").is_none());
        assert!(headers.get("content-length").is_none());
        assert!(headers.get("x-api-key").is_none());
        assert_eq!(
            headers.get("authorization").expect("auth"),
            "Bearer at-x",
            "client authorization replaced by the account credential"
        );
        assert_eq!(
            headers.get("anthropic-version").expect("kept"),
            "2023-06-01"
        );
        assert_eq!(
            headers.get("content-type").expect("kept"),
            "application/json"
        );
    }

    #[test]
    fn an_apikey_account_sends_x_api_key() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer client"));
        let credential = AccountCredential::Apikey {
            api_key: "sk-ant-api03-k".into(),
        };
        let headers = sent_headers(headers, &credential);
        assert_eq!(headers.get("x-api-key").expect("key"), "sk-ant-api03-k");
        assert!(headers.get("authorization").is_none());
    }

    // PROXY-08: a non-length error (no `LengthLimitError` in its source chain)
    // must NOT be classified as a length-limit hit — pins the 413-vs-400 branch
    // so a generic body-read failure stays a 400, not a 413.
    #[test]
    fn is_length_limit_error_false_for_non_length_error() {
        let io_err = std::io::Error::other("connection reset");
        let err = axum::Error::new(io_err);
        assert!(
            !is_length_limit_error(&err),
            "a plain IO error is not a length-limit error"
        );
    }

    // PROXY-04: hop-by-hop / framing headers are stripped from the upstream
    // response, but `content-encoding` passes through (we relay the compressed
    // body byte-for-byte).
    #[test]
    fn sanitize_response_headers_strips_hop_by_hop_and_keeps_content_encoding() {
        let mut headers = HeaderMap::new();
        for name in [
            "transfer-encoding",
            "connection",
            "keep-alive",
            "trailer",
            "upgrade",
            "proxy-authenticate",
            "content-length",
        ] {
            headers.insert(
                http::header::HeaderName::from_static(name),
                HeaderValue::from_static("x"),
            );
        }
        headers.insert("content-encoding", HeaderValue::from_static("gzip"));
        headers.insert("content-type", HeaderValue::from_static("application/json"));

        let out = sanitize_response_headers(&headers);

        for name in [
            "transfer-encoding",
            "connection",
            "keep-alive",
            "trailer",
            "upgrade",
            "proxy-authenticate",
            "content-length",
        ] {
            assert!(out.get(name).is_none(), "{name} must be stripped");
        }
        assert_eq!(
            out.get("content-encoding").expect("content-encoding kept"),
            "gzip",
            "content-encoding must pass through (body relayed byte-identically)"
        );
        assert_eq!(
            out.get("content-type").expect("content-type kept"),
            "application/json"
        );
    }

    #[test]
    fn people_go_first_and_safety_checks_do_not_wait() {
        let mut ctx = ctx_for_group("m", BackendGroup::Claude);
        for (kind, priority) in [
            ("security", Priority::Now),
            ("user", Priority::First),
            ("other", Priority::First),
            ("compact", Priority::First),
            ("subagent", Priority::Later),
            ("progress", Priority::Later),
        ] {
            ctx.kind = Some(kind.into());
            assert_eq!(ctx.priority(), priority, "{kind}");
        }
    }

    #[test]
    fn classify_follows_the_taxonomy_table() {
        let empty = HeaderMap::new();
        let mut with_retry = HeaderMap::new();
        with_retry.insert("retry-after", HeaderValue::from_static("2"));

        assert_eq!(classify(StatusCode::OK, &empty), UpstreamSignal::Relay);
        assert_eq!(
            classify(StatusCode::NOT_FOUND, &empty),
            UpstreamSignal::Relay,
            "4xx other than 401/429 relays as-is"
        );
        assert_eq!(
            classify(StatusCode::TOO_MANY_REQUESTS, &with_retry),
            UpstreamSignal::RateLimited {
                retry_after: Some(Duration::from_secs(2)),
            }
        );
        assert_eq!(
            classify(StatusCode::TOO_MANY_REQUESTS, &empty),
            UpstreamSignal::RateLimited { retry_after: None }
        );
        assert_eq!(
            classify(StatusCode::UNAUTHORIZED, &empty),
            UpstreamSignal::AuthRejected
        );
        assert_eq!(
            classify(StatusCode::INTERNAL_SERVER_ERROR, &empty),
            UpstreamSignal::Transient
        );
        assert_eq!(
            classify(StatusCode::SERVICE_UNAVAILABLE, &empty),
            UpstreamSignal::Transient
        );
    }

    #[test]
    fn parse_retry_after_accepts_seconds_and_rejects_garbage() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None, "absent header");

        headers.insert("retry-after", HeaderValue::from_static("2"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(2)));

        headers.insert("retry-after", HeaderValue::from_static("  30 "));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(30)));

        headers.insert("retry-after", HeaderValue::from_static("0"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));

        headers.insert(
            "retry-after",
            HeaderValue::from_static("Wed, 21 Oct 2026 07:28:00 GMT"),
        );
        assert_eq!(
            parse_retry_after(&headers),
            None,
            "HTTP-date form unsupported"
        );

        headers.insert("retry-after", HeaderValue::from_static("-3"));
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn condense_error_body_surfaces_the_real_upstream_reason() {
        // Anthropic/codex error shape → "type: message".
        assert_eq!(
            condense_error_body(
                br#"{"type":"error","error":{"type":"rate_limit_error","message":"overloaded"}}"#
            ),
            "rate_limit_error: overloaded"
        );
        // type-only (no message) → just the type (e.g. their own transient 429).
        assert_eq!(
            condense_error_body(br#"{"error":{"type":"overloaded_error"}}"#),
            "overloaded_error"
        );
        // Non-JSON / empty bodies degrade to a trimmed excerpt, never panic.
        assert_eq!(
            condense_error_body(b"upstream proxy: 429 Too Many Requests"),
            "upstream proxy: 429 Too Many Requests"
        );
        assert_eq!(condense_error_body(b"   \n  "), "<empty body>");
    }

    // ---- mock upstream + integration tests ----

    #[derive(Debug, Clone)]
    enum Scripted {
        /// 200 JSON with unified rate-limit headers.
        Ok {
            body: &'static str,
        },
        /// [`Scripted::Ok`] reporting this 7d `utilization` instead of 0.42.
        OkUtil {
            body: &'static str,
            utilization: &'static str,
        },
        /// 200 `text/event-stream` with this exact body.
        OkSse {
            body: &'static str,
        },
        /// 200 `text/event-stream` with a runtime-built (owned) body — used for
        /// large bodies that can't be a `&'static str` const (e.g. ~50 KiB of
        /// SSE for the raw-io full-capture test).
        OkSseOwned {
            body: String,
        },
        Rate {
            retry_after: Option<u64>,
        },
        /// 401 unless the bearer token matches one of `accept`.
        RequireBearer {
            accept: &'static [&'static str],
            body: &'static str,
        },
        /// [`Scripted::RequireBearer`] that first runs a test hook. The seam
        /// that makes "a re-login lands while a stale-credential request is in
        /// flight" DETERMINISTIC (`docs/keys-history/relogin-trace.md`): the
        /// hook runs inside the upstream call, so the roster has already
        /// changed by the time the answer reaches the forwarding loop.
        RequireBearerAfterHook {
            accept: &'static [&'static str],
            body: &'static str,
            hook: Hook,
        },
    }

    /// A test callback the mock upstream runs before answering. Manual `Debug`
    /// (a closure has none) so [`Scripted`] keeps its derives.
    #[derive(Clone)]
    struct Hook(Arc<dyn Fn() + Send + Sync>);

    impl std::fmt::Debug for Hook {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Hook")
        }
    }

    #[derive(Debug, Clone)]
    struct Seen {
        authorization: Option<String>,
        x_api_key: Option<String>,
        path: String,
    }

    #[derive(Clone, Default)]
    struct MockShared {
        script: Arc<Mutex<VecDeque<Scripted>>>,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    async fn mock_handler(
        axum::extract::State(shared): axum::extract::State<MockShared>,
        req: axum::extract::Request,
    ) -> axum::response::Response {
        let auth = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let key = req
            .headers()
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        shared.seen.lock().expect("seen lock").push(Seen {
            authorization: auth.clone(),
            x_api_key: key,
            path: req.uri().path().to_string(),
        });
        let next = shared
            .script
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or(Scripted::Ok { body: "{}" });
        let reset_7d = SystemTime::now() + Duration::from_secs(86_400);
        let epoch = |t: SystemTime| {
            t.duration_since(UNIX_EPOCH)
                .expect("future")
                .as_secs()
                .to_string()
        };
        match next {
            Scripted::Ok { body } => http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .header("anthropic-ratelimit-unified-7d-utilization", "0.42")
                .header("anthropic-ratelimit-unified-7d-reset", epoch(reset_7d))
                .body(axum::body::Body::from(body))
                .expect("response"),
            Scripted::OkUtil { body, utilization } => http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .header("anthropic-ratelimit-unified-7d-utilization", utilization)
                .header("anthropic-ratelimit-unified-7d-reset", epoch(reset_7d))
                .body(axum::body::Body::from(body))
                .expect("response"),
            Scripted::OkSse { body } => http::Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(body))
                .expect("response"),
            Scripted::OkSseOwned { body } => http::Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(body))
                .expect("response"),
            Scripted::Rate { retry_after } => {
                let mut builder = http::Response::builder()
                    .status(429)
                    .header("content-type", "application/json");
                if let Some(secs) = retry_after {
                    builder = builder.header("retry-after", secs.to_string());
                }
                builder
                    .body(axum::body::Body::from(
                        r#"{"type":"error","error":{"type":"rate_limit_error"}}"#,
                    ))
                    .expect("response")
            }
            Scripted::RequireBearerAfterHook { accept, body, hook } => {
                (hook.0)();
                bearer_response(auth.as_deref(), accept, body)
            }
            Scripted::RequireBearer { accept, body } => {
                let authorized = auth
                    .as_deref()
                    .is_some_and(|a| accept.iter().any(|t| a == format!("Bearer {t}")));
                if authorized {
                    http::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body))
                        .expect("response")
                } else {
                    http::Response::builder()
                        .status(401)
                        .body(axum::body::Body::from(
                            r#"{"type":"error","error":{"type":"authentication_error"}}"#,
                        ))
                        .expect("response")
                }
            }
        }
    }

    /// 200 `body` when the bearer is in `accept`, else 401 — the shared body
    /// of the two `RequireBearer*` scripted replies.
    fn bearer_response(
        auth: Option<&str>,
        accept: &'static [&'static str],
        body: &'static str,
    ) -> axum::response::Response {
        let authorized = auth.is_some_and(|a| accept.iter().any(|t| a == format!("Bearer {t}")));
        if authorized {
            http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body))
                .expect("response")
        } else {
            http::Response::builder()
                .status(401)
                .body(axum::body::Body::from(
                    r#"{"type":"error","error":{"type":"authentication_error"}}"#,
                ))
                .expect("response")
        }
    }

    async fn token_handler() -> axum::response::Response {
        http::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                r#"{"access_token":"at-new","refresh_token":"rt-new","expires_in":3600}"#,
            ))
            .expect("response")
    }

    /// In-process mock upstream on 127.0.0.1:0; also serves the token
    /// endpoint at `/mock/token`.
    async fn spawn_mock(shared: MockShared) -> String {
        let app = Router::new()
            .route("/mock/token", post(token_handler))
            .fallback(mock_handler)
            .with_state(shared);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr: SocketAddr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn oauth_account(name: &str, token: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Oauth {
                account_uuid: format!("uuid-{name}"),
                access_token: token.to_string(),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: far_future_ms(),
                tier: None,
                last_refresh_ms: None,
                login_expires_at_ms: None,
            },
        }
    }

    fn test_state(upstream: &str, accounts: Vec<AccountConfig>) -> AppState {
        let mut config = Config {
            upstream: upstream.to_string(),
            accounts,
            ..Default::default()
        };
        // Idle probing is always-on by default (#45); left enabled it would
        // spawn background max_tokens=1 probes that race this test's upstream.
        config.proxy.idle_probe.enabled = false;
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = None; // never touch the real user config in tests
                                  // Never touch the user's real persistence logs in tests (same isolation
                                  // discipline as `config_path`): a driven request must not append to the
                                  // real activity / raw-io files under `~/.local/state/llmux`.
        state.activity_log_path = None;
        state.raw_io_path = None;
        state
            .pool
            .evaluate(None, &state.select_params(), SystemTime::now());
        state
    }

    fn client_request(body: &str) -> axum::extract::Request {
        http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .header("x-api-key", "client-supplied-key")
            .header("accept-encoding", "gzip")
            .body(axum::body::Body::from(body.to_string()))
            .expect("request")
    }

    async fn response_body(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec()
    }

    #[tokio::test]
    async fn happy_path_relays_body_and_rewrites_auth() {
        let shared = MockShared::default();
        shared.script.lock().expect("lock").push_back(Scripted::Ok {
            body: r#"{"id":"msg_1","usage":{"input_tokens":7,"output_tokens":3}}"#,
        });
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(&upstream, vec![oauth_account("a", "at-a")]);

        let response = forward(&state, client_request(r#"{"model":"m"}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_body(response).await;
        assert_eq!(
            body, br#"{"id":"msg_1","usage":{"input_tokens":7,"output_tokens":3}}"#,
            "body must be byte-identical"
        );

        let seen = shared.seen.lock().expect("lock").clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].authorization.as_deref(), Some("Bearer at-a"));
        assert_eq!(seen[0].x_api_key, None, "client x-api-key stripped");
        assert_eq!(seen[0].path, "/v1/messages");

        // Rate-limit headers were recorded into the pool.
        let snapshot = state.pool.snapshot();
        let account = &snapshot.accounts[0];
        let seven = account.seven_day.expect("7d window recorded");
        assert!((seven.utilization - 0.42).abs() < 1e-9);

        // Usage extracted from the JSON body into the proxy totals.
        let totals = state.totals.get(&AccountId("a".into()));
        assert_eq!(totals.requests, 1);
        assert_eq!(totals.input_tokens, 7);
        assert_eq!(totals.output_tokens, 3);
    }

    /// The captured raw-io records under `path` (store + any legacy file) as
    /// jsonl text — `NotFound` until the first record lands.
    fn raw_io_contents(path: &std::path::Path) -> std::io::Result<String> {
        let records = crate::proxy::raw_io::load_all(path);
        if records.is_empty() {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok(records
            .iter()
            .filter_map(|r| serde_json::to_string(r).ok())
            .collect::<Vec<_>>()
            .join("\n"))
    }

    #[tokio::test]
    async fn raw_io_capture_records_payloads_without_changing_the_client_body() {
        // Feature B: with capture armed into a tempdir, the body delivered to
        // the client must be byte-identical (capture is observe-only), AND a
        // RawIoRecord carrying the request + response bodies must be written.
        let shared = MockShared::default();
        shared.script.lock().expect("lock").push_back(Scripted::Ok {
            body: r#"{"id":"msg_1","usage":{"input_tokens":7,"output_tokens":3}}"#,
        });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        let dir = std::env::temp_dir().join(format!(
            "llmux-rawio-fwd-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let raw_path = dir.join("raw-io.jsonl");
        state.raw_io_path = Some(raw_path.clone());
        assert!(state.config.raw_io.enabled, "capture on by default");

        let response = forward(&state, client_request(r#"{"model":"m","x":"req"}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_body(response).await;
        assert_eq!(
            body, br#"{"id":"msg_1","usage":{"input_tokens":7,"output_tokens":3}}"#,
            "client body must be byte-identical — capture must not mutate it"
        );

        let contents = raw_io_contents(&raw_path).expect("raw-io written");
        let record: crate::proxy::raw_io::RawIoRecord =
            serde_json::from_str(contents.trim()).expect("one parseable record");
        assert_eq!(record.request_body, r#"{"model":"m","x":"req"}"#);
        assert_eq!(
            record.response_body,
            r#"{"id":"msg_1","usage":{"input_tokens":7,"output_tokens":3}}"#
        );
        assert_eq!(record.status, Some(200));
        assert_eq!(record.account.as_deref(), Some("a"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn raw_io_disabled_writes_nothing() {
        // enabled = false ⇒ no record, and the request still succeeds.
        let shared = MockShared::default();
        shared.script.lock().expect("lock").push_back(Scripted::Ok {
            body: r#"{"ok":1}"#,
        });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        let dir = std::env::temp_dir().join(format!(
            "llmux-rawio-off-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let raw_path = dir.join("raw-io.jsonl");
        state.raw_io_path = Some(raw_path.clone());
        // The capture gate reads the LIVE holder (config-editor v1), seeded
        // from config at boot — flip the holder like a runtime toggle would.
        state.config.raw_io.enabled = false;
        state
            .settings_live
            .raw_io_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);

        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !raw_path.exists(),
            "disabled capture must not create the log"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn raw_io_captures_sse_passthrough_without_changing_bytes() {
        // The Claude SSE passthrough path: client receives byte-identical SSE,
        // and the teed bytes are recorded as the response_body.
        const SSE_BODY: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n";
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::OkSse { body: SSE_BODY });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        let dir = std::env::temp_dir().join(format!(
            "llmux-rawio-sse-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let raw_path = dir.join("raw-io.jsonl");
        state.raw_io_path = Some(raw_path.clone());

        let response = forward(&state, client_request(r#"{"stream":true}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_body(response).await;
        assert_eq!(body, SSE_BODY.as_bytes(), "SSE passthrough byte-identical");

        // The record is flushed in the finish closure after the stream ends.
        let mut contents = String::new();
        for _ in 0..50 {
            if let Ok(c) = raw_io_contents(&raw_path) {
                if !c.trim().is_empty() {
                    contents = c;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let record: crate::proxy::raw_io::RawIoRecord =
            serde_json::from_str(contents.trim()).expect("one parseable record");
        assert_eq!(record.request_body, r#"{"stream":true}"#);
        assert!(
            record.response_body.contains("message_start")
                && record.response_body.contains("message_delta"),
            "teed SSE bytes captured as response_body, got: {}",
            record.response_body
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Build a streamed SSE body of roughly `target_bytes` total: a
    /// `message_start`, one fat `content_block_delta` whose text payload pads the
    /// body out past `target_bytes`, then a `message_delta`. The middle padding
    /// is a marker run we can assert survived capture in full.
    fn big_sse_body(target_bytes: usize, marker: char) -> String {
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n";
        let delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n";
        let pad = marker.to_string().repeat(target_bytes);
        let block = format!(
            "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"text_delta\",\"text\":\"{pad}\"}}}}\n\n"
        );
        format!("{start}{block}{delta}")
    }

    #[tokio::test]
    async fn raw_io_captures_full_streamed_response_beyond_8kib_debug_limit() {
        // The decoupling proof (Feature B): a streamed response LARGER than the
        // 8 KiB debug BODY_LOG_LIMIT but under max_body_bytes is captured IN FULL
        // — not truncated at 8 KiB. We tee ~50 KiB of SSE and assert the
        // recorded response_body holds every streamed byte, while the client
        // still receives a byte-identical stream.
        let sse_body = big_sse_body(50_000, 'Q');
        assert!(
            sse_body.len() > BODY_LOG_LIMIT,
            "test body must exceed the 8 KiB debug cap to be meaningful (got {})",
            sse_body.len()
        );
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::OkSseOwned {
                body: sse_body.clone(),
            });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        // Default max_body_bytes (8 MiB) easily holds the ~50 KiB body.
        assert_eq!(
            state.config.raw_io.max_body_bytes,
            crate::proxy::raw_io::RESPONSE_CAP_BYTES
        );
        let dir = std::env::temp_dir().join(format!(
            "llmux-rawio-full-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let raw_path = dir.join("raw-io.jsonl");
        state.raw_io_path = Some(raw_path.clone());

        let response = forward(&state, client_request(r#"{"stream":true}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_body(response).await;
        // Capture must not change what the client receives.
        assert_eq!(
            body,
            sse_body.as_bytes(),
            "client receives the full streamed body byte-identical"
        );

        let mut contents = String::new();
        for _ in 0..100 {
            if let Ok(c) = raw_io_contents(&raw_path) {
                if !c.trim().is_empty() {
                    contents = c;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let record: crate::proxy::raw_io::RawIoRecord =
            serde_json::from_str(contents.trim()).expect("one parseable record");
        // The whole streamed body is retained — NOT clipped at 8 KiB, and no
        // truncation marker (it is well under the 8 MiB cap).
        assert!(
            !record.response_body.contains("…[truncated"),
            "a ~50 KiB body under the cap is NOT truncated"
        );
        assert_eq!(
            record.response_body.len(),
            sse_body.len(),
            "captured response_body holds every streamed byte (full retention, \
             decoupled from the 8 KiB debug limit)"
        );
        assert_eq!(
            record.response_body, sse_body,
            "captured bytes are exactly the streamed bytes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn raw_io_streamed_response_over_cap_is_truncated_with_marker() {
        // A streamed response OVER max_body_bytes is truncated at the cap with
        // the marker; the client still receives the full byte-identical stream
        // (the cap bounds only the stored copy, never the relay).
        let sse_body = big_sse_body(20_000, 'W');
        let cap = 4096usize; // well under the body, and under the 8 KiB debug cap
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::OkSseOwned {
                body: sse_body.clone(),
            });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        state.config.raw_io.max_body_bytes = cap; // override the cap
        let dir = std::env::temp_dir().join(format!(
            "llmux-rawio-cap-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let raw_path = dir.join("raw-io.jsonl");
        state.raw_io_path = Some(raw_path.clone());

        let response = forward(&state, client_request(r#"{"stream":true}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_body(response).await;
        assert_eq!(
            body,
            sse_body.as_bytes(),
            "client still receives the full body byte-identical despite the cap"
        );

        let mut contents = String::new();
        for _ in 0..100 {
            if let Ok(c) = raw_io_contents(&raw_path) {
                if !c.trim().is_empty() {
                    contents = c;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let record: crate::proxy::raw_io::RawIoRecord =
            serde_json::from_str(contents.trim()).expect("one parseable record");
        assert!(
            record.response_body.contains("…[truncated"),
            "a body over max_body_bytes is truncated with the marker, got len {}",
            record.response_body.len()
        );
        // The kept prefix (before the marker) is bounded by the override cap.
        let kept = record
            .response_body
            .split("…[truncated")
            .next()
            .expect("prefix");
        assert!(
            kept.len() <= cap,
            "kept prefix ({}) is within the override cap ({cap})",
            kept.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn long_429_parks_account_and_switches_to_next() {
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::Rate {
                retry_after: Some(60),
            });
            script.push_back(Scripted::Ok {
                body: r#"{"ok":1}"#,
            });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );

        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_body(response).await, br#"{"ok":1}"#);

        let seen = shared.seen.lock().expect("lock").clone();
        let auths: Vec<_> = seen
            .iter()
            .filter_map(|s| s.authorization.clone())
            .collect();
        assert_eq!(
            auths,
            vec!["Bearer at-a".to_string(), "Bearer at-b".to_string()],
            "429'd account a, retried on b"
        );

        let snapshot = state.pool.snapshot();
        let a = snapshot
            .accounts
            .iter()
            .find(|acct| acct.id.0 == "a")
            .expect("a");
        assert!(a.cooldown_until.is_some(), "a parked by record_429");
        assert_eq!(state.pool.shared_current(), Some(AccountId("b".into())));
    }

    // ---- issue #392: 5.6 reasoning is read where it was produced ----

    /// A Messages request that sends back one thinking block per signature.
    fn turn(model: &str, signatures: &[&str]) -> axum::extract::Request {
        let (parts, body) = messages_turn(model, signatures);
        axum::extract::Request::from_parts(parts, body.to_string().into())
    }

    fn messages_turn(
        model: &str,
        signatures: &[&str],
    ) -> (http::request::Parts, serde_json::Value) {
        let mut messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        for signature in signatures {
            messages.push(serde_json::json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "", "signature": signature},
                {"type": "text", "text": "ok"},
            ]}));
            messages.push(serde_json::json!({"role": "user", "content": "go on"}));
        }
        let body = serde_json::json!({"model": model, "max_tokens": 16, "messages": messages});
        (client_request("").into_parts().0, body)
    }

    /// A non-streamed answer holding one signed thinking block.
    fn thought(signature: &str) -> Scripted {
        let body = serde_json::json!({"type": "message", "role": "assistant", "content": [
            {"type": "thinking", "thinking": "", "signature": signature},
            {"type": "text", "text": "ok"},
        ]});
        Scripted::Ok {
            body: Box::leak(body.to_string().into_boxed_str()),
        }
    }

    /// The same answer as a stream.
    fn streamed_thought(signature: &str) -> Scripted {
        let delta = serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": signature}});
        Scripted::OkSseOwned {
            body: format!(
                "event: content_block_delta\ndata: {delta}\n\n\
                 event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            ),
        }
    }

    async fn two_accounts(shared: &MockShared) -> AppState {
        let upstream = spawn_mock(shared.clone()).await;
        test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        )
    }

    /// Send `request`, answered upstream by `script`; the account that served.
    async fn served(
        shared: &MockShared,
        state: &AppState,
        script: impl IntoIterator<Item = Scripted>,
        request: axum::extract::Request,
    ) -> String {
        shared.script.lock().expect("lock").extend(script);
        let response = forward(state, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        response_body(response).await;
        let last = bearers(shared).pop().expect("an upstream call");
        last.trim_start_matches("Bearer at-").to_string()
    }

    /// Make `to` score far higher than `from`, and run the 60 s tick.
    fn tick_moves_current(state: &AppState, from: &str, to: &str) {
        record_7d(state, from, 0.90);
        record_7d(state, to, 0.05);
        state
            .pool
            .evaluate(None, &state.select_params(), SystemTime::now());
        assert_eq!(state.pool.shared_current(), Some(AccountId(to.into())));
    }

    fn unpark(state: &AppState, account: &str) {
        let id = AccountId(account.into());
        let fingerprint = state.pool.fingerprint(&id).expect("account");
        assert!(state
            .pool
            .clear_cooldown_if(&id, &fingerprint, SystemTime::now()));
    }

    #[tokio::test]
    async fn a_5_6_conversation_stays_with_its_reasoning_when_the_current_moves() {
        for answer in [thought, streamed_thought] {
            let shared = MockShared::default();
            let state = two_accounts(&shared).await;
            let opus = "claude-opus-5-6";
            let first = served(&shared, &state, [answer("s1")], turn(opus, &[])).await;
            assert_eq!(first, "a");
            tick_moves_current(&state, "a", "b");

            // Its next turn, by alias too, goes back to `a`.
            let next = served(&shared, &state, [], turn("opus[1m]", &["s1"])).await;
            assert_eq!(next, "a");
            // Nothing to keep: a new or compacted conversation, a block nobody
            // here produced, and an older model all follow the current.
            for request in [
                turn(opus, &[]),
                turn(opus, &["from elsewhere"]),
                turn("claude-opus-5-5", &["s1"]),
            ] {
                assert_eq!(served(&shared, &state, [], request).await, "b");
            }

            let snapshot = state.pool.snapshot();
            assert_eq!(
                state.pool.shared_current(),
                Some(AccountId("b".into())),
                "a kept conversation never moves the current account"
            );
            assert!(
                snapshot.accounts.iter().all(|a| a.in_flight == 0),
                "kept leases are released"
            );
        }
    }

    #[tokio::test]
    async fn a_5_6_conversation_leaves_on_a_429_and_returns_to_most_of_its_reasoning() {
        let shared = MockShared::default();
        let state = two_accounts(&shared).await;
        served(&shared, &state, [thought("s1")], turn("sonnet", &[])).await;
        served(&shared, &state, [thought("s2")], turn("sonnet", &["s1"])).await;
        // 429 on `a`: the same request is answered by `b`, and the
        // conversation goes on there while `a` is parked.
        let limited = Scripted::Rate {
            retry_after: Some(60),
        };
        let script = [limited, thought("s3")];
        let moved = served(&shared, &state, script, turn("sonnet", &["s1", "s2"])).await;
        assert_eq!(moved, "b");
        let all = ["s1", "s2", "s3"];
        assert_eq!(served(&shared, &state, [], turn("sonnet", &all)).await, "b");
        unpark(&state, "a");
        assert_eq!(served(&shared, &state, [], turn("sonnet", &all)).await, "a");
        // Compacted on `b`: what `a` produced is gone, so `b` keeps it, also
        // when `a` is the current account.
        tick_moves_current(&state, "b", "a");
        let compacted = turn("sonnet", &["s3"]);
        assert_eq!(served(&shared, &state, [], compacted).await, "b");
    }

    /// `/model` from Opus to Sonnet: Sonnet cannot read the Opus blocks on any
    /// account, so only its own block decides.
    #[tokio::test]
    async fn a_sonnet_request_is_not_placed_by_opus_blocks() {
        let shared = MockShared::default();
        let state = two_accounts(&shared).await;
        served(&shared, &state, [thought("o1")], turn("opus", &[])).await;
        served(&shared, &state, [thought("o2")], turn("opus", &["o1"])).await;
        tick_moves_current(&state, "a", "b");
        let first = turn("sonnet", &["o1", "o2"]);
        assert_eq!(served(&shared, &state, [thought("s1")], first).await, "b");
        tick_moves_current(&state, "b", "a");
        let next = turn("sonnet", &["o1", "o2", "s1"]);
        assert_eq!(served(&shared, &state, [], next).await, "b");
        let opus = turn("opus", &["o1", "o2", "s1"]);
        assert_eq!(served(&shared, &state, [], opus).await, "a");
    }

    /// A key's own pool still comes first (`.prd/28` rule 3): reasoning
    /// produced on a shared subscription does not hold the key there.
    #[tokio::test]
    async fn a_recovered_lent_subscription_serves_its_key_before_kept_reasoning() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
            },
        );
        let k = |signatures: &[&str]| as_tenant(turn("opus", signatures), "k-1");
        let limited = Scripted::Rate {
            retry_after: Some(6),
        };
        let script = [limited, thought("s1")];
        assert_eq!(served(&shared, &state, script, k(&[])).await, "s");
        assert_eq!(served(&shared, &state, [], k(&["s1"])).await, "s");
        unpark(&state, "lent");
        assert_eq!(served(&shared, &state, [], k(&["s1"])).await, "lent");
    }

    // ---- the same for Codex, on both wires a client speaks ----

    /// How a Codex conversation reaches llmux.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Wire {
        ClaudeCode,
        /// A Messages client that asked for one JSON answer.
        MessagesJson,
        CodexCli,
        /// A Responses client that asked for one JSON answer. llmux still
        /// streams from Codex, and puts the answer together itself.
        ResponsesJson,
    }

    const WIRES: [Wire; 4] = [
        Wire::ClaudeCode,
        Wire::MessagesJson,
        Wire::CodexCli,
        Wire::ResponsesJson,
    ];

    /// A turn that sends `kept` back the way the client was given it.
    fn codex_request(wire: Wire, model: &str, kept: &[&str]) -> axum::extract::Request {
        if matches!(wire, Wire::CodexCli | Wire::ResponsesJson) {
            let mut input = vec![serde_json::json!({"role": "user", "content": "hi"})];
            for sealed in kept {
                input.push(serde_json::json!({"type": "reasoning", "summary": [],
                    "encrypted_content": sealed}));
                input.push(serde_json::json!({"role": "user", "content": "go on"}));
            }
            let stream = wire == Wire::CodexCli;
            let body = serde_json::json!({"model": model, "stream": stream, "input": input});
            let mut request = client_request(&body.to_string());
            *request.uri_mut() = "/v1/responses".parse().expect("uri");
            return request;
        }
        let signatures: Vec<String> = kept
            .iter()
            .map(|sealed| format!("llmux-rs1:codex:{sealed}"))
            .collect();
        let signatures: Vec<&str> = signatures.iter().map(String::as_str).collect();
        let (parts, mut messages) = messages_turn(model, &signatures);
        messages["thinking"] = serde_json::json!({"type": "adaptive"});
        messages["stream"] = (wire == Wire::ClaudeCode).into();
        axum::extract::Request::from_parts(parts, messages.to_string().into())
    }

    fn codex_thought(sealed: &str) -> Scripted {
        codex_answer(sealed, serde_json::json!([]))
    }

    /// A Codex answer that thought: the reasoning item, then the text. The
    /// item is announced with a ciphertext that is not the reasoning yet.
    /// `changes` is what Codex did to the input.
    fn codex_answer(sealed: &str, changes: serde_json::Value) -> Scripted {
        let reasoning = |sealed| {
            serde_json::json!({"type": "reasoning", "id": "rs_1", "summary": [],
                "encrypted_content": sealed})
        };
        let message = serde_json::json!({"type": "message", "id": "msg_1", "role": "assistant",
            "status": "completed", "content": [{"type": "output_text", "text": "ok"}]});
        let events = [
            serde_json::json!({"type": "response.created",
                "response": {"id": "resp_1", "status": "in_progress"}}),
            serde_json::json!({"type": "response.output_item.added", "output_index": 0,
                "item": reasoning("announced")}),
            serde_json::json!({"type": "response.output_item.done", "output_index": 0,
                "item": reasoning(sealed)}),
            serde_json::json!({"type": "response.output_item.done", "output_index": 1,
                "item": message}),
            serde_json::json!({"type": "response.completed", "response": {"id": "resp_1",
                "status": "completed", "input_transformations": changes,
                "usage": {"input_tokens": 9, "output_tokens": 3}}}),
        ];
        Scripted::OkSseOwned {
            body: events
                .iter()
                .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap_or("")))
                .collect(),
        }
    }

    /// Codex accounts `a` and `b`, with a Claude account beside them.
    async fn two_codex_accounts(shared: &MockShared) -> AppState {
        let upstream = spawn_mock(shared.clone()).await;
        let accounts = vec![
            codex_account("a", "at-a"),
            codex_account("b", "at-b"),
            oauth_account("claude", "at-claude"),
        ];
        pool_state(&upstream, accounts, |c| c.codex.upstream = upstream.clone())
    }

    fn tick_moves_codex(state: &AppState, from: &str, to: &str) {
        record_7d(state, from, 0.90);
        record_7d(state, to, 0.05);
        let codex = BackendGroup::Codex;
        let now = SystemTime::now();
        state
            .pool
            .evaluate(Some(codex), &state.select_params(), now);
        let current = state.pool.snapshot().current_for_group(codex).cloned();
        assert_eq!(current, Some(AccountId(to.into())));
    }

    /// Send one turn; the account that served, and the reasoning the CLIENT
    /// was given: it is what the next turn has to send back.
    async fn codex_turn(
        shared: &MockShared,
        state: &AppState,
        script: impl IntoIterator<Item = Scripted>,
        request: axum::extract::Request,
    ) -> (String, Option<String>) {
        shared.script.lock().expect("lock").extend(script);
        let response = forward(state, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(response_body(response).await).expect("text");
        let given = ["llmux-rs1:codex:", "\"encrypted_content\":\""]
            .iter()
            .find_map(|lead| Some(body.rsplit_once(lead)?.1.split_once('"')?.0.to_string()));
        let last = bearers(shared).pop().expect("an upstream call");
        (last.trim_start_matches("Bearer at-").to_string(), given)
    }

    #[tokio::test]
    async fn a_codex_conversation_stays_with_its_reasoning_when_the_current_moves() {
        for wire in WIRES {
            let shared = MockShared::default();
            let state = two_codex_accounts(&shared).await;
            let ask = |model, kept: &[&str]| codex_request(wire, model, kept);
            let astra = "gpt-6.3-astra";
            let first = codex_turn(&shared, &state, [codex_thought("c1")], ask(astra, &[])).await;
            assert_eq!(first, ("a".into(), Some("c1".into())), "{wire:?}");
            tick_moves_codex(&state, "a", "b");

            // The next turn goes back to `a`, on another Codex model too: the
            // reasoning belongs to the account, not to the model.
            for model in [astra, "gpt-6.2-sol"] {
                let script = [codex_thought("c2")];
                let (next, _) = codex_turn(&shared, &state, script, ask(model, &["c1"])).await;
                assert_eq!(next, "a", "{wire:?} {model}");
            }
            // Nothing to keep, or reasoning nobody here produced: the current.
            for kept in [&[][..], &["from elsewhere"]] {
                let script = [codex_thought("c3")];
                let (free, _) = codex_turn(&shared, &state, script, ask(astra, kept)).await;
                assert_eq!(free, "b", "{wire:?} {kept:?}");
            }
            let snapshot = state.pool.snapshot();
            let current = snapshot.current_for_group(BackendGroup::Codex);
            assert_eq!(current, Some(&AccountId("b".into())), "{wire:?}: not moved");
            let idle = snapshot.accounts.iter().all(|a| a.in_flight == 0);
            assert!(idle, "{wire:?}: kept leases are released");
        }
    }

    /// Codex says so only in its answer, so the log is where to find it.
    #[tokio::test]
    async fn reasoning_that_codex_did_not_read_is_logged_on_every_wire() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let left_out = serde_json::json!([
            {"type": "reasoning", "id": "rs_0", "action": "removed", "reason": "prefix_mismatch"}]);
        for wire in WIRES {
            let shared = MockShared::default();
            let state = two_codex_accounts(&shared).await;
            let ask = |kept: &[&str]| codex_request(wire, "gpt-6.3-astra", kept);
            let (tx, mut rx) = tokio::sync::mpsc::channel(256);
            let logs = tracing_subscriber::registry().with(crate::logging::ChannelLayer::new(tx));
            let guard = tracing::subscriber::set_default(logs);
            codex_turn(&shared, &state, [codex_thought("c1")], ask(&[])).await;
            let script = [codex_answer("c2", left_out.clone())];
            codex_turn(&shared, &state, script, ask(&["c1"])).await;
            drop(guard);
            let mut warnings = Vec::new();
            while let Ok(line) = rx.try_recv() {
                if line.message.contains("codex did not read reasoning") {
                    warnings.push(line.text());
                }
            }
            assert_eq!(warnings.len(), 1, "{wire:?}: {warnings:?}");
            for part in ["account=a", "reasons=prefix_mismatch", "id="] {
                assert!(warnings[0].contains(part), "{wire:?}: {}", warnings[0]);
            }
        }
    }

    /// Both wires name the same block: a conversation begun in Claude Code and
    /// one in the Codex CLI are placed by the same rule, 429 included.
    #[tokio::test]
    async fn a_codex_conversation_leaves_on_a_429_and_returns_to_most_of_its_reasoning() {
        // With and without a time to come back: both park the account.
        let limits = WIRES.map(|w| (w, Some(60))).into_iter();
        for (wire, retry_after) in limits.chain(WIRES.map(|w| (w, None))) {
            let shared = MockShared::default();
            let state = two_codex_accounts(&shared).await;
            let ask = |kept: &[&str]| codex_request(wire, "gpt-6.3-astra", kept);
            codex_turn(&shared, &state, [codex_thought("c1")], ask(&[])).await;
            codex_turn(&shared, &state, [codex_thought("c2")], ask(&["c1"])).await;
            let limited = Scripted::Rate { retry_after };
            let script = [limited, codex_thought("c3")];
            let moved = codex_turn(&shared, &state, script, ask(&["c1", "c2"])).await;
            assert_eq!(moved, ("b".into(), Some("c3".into())), "{wire:?}");
            let all = ["c1", "c2", "c3"];
            let script = [codex_thought("c4")];
            let parked = codex_turn(&shared, &state, script, ask(&all)).await;
            assert_eq!(parked.0, "b", "{wire:?}: `a` is still parked");
            unpark(&state, "a");
            let script = [codex_thought("c5")];
            let back = codex_turn(&shared, &state, script, ask(&all)).await;
            assert_eq!(back.0, "a", "{wire:?}: two of its three blocks are there");
        }
    }

    #[tokio::test]
    async fn short_429_waits_and_retries_same_account() {
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::Rate {
                retry_after: Some(0),
            });
            script.push_back(Scripted::Ok {
                body: r#"{"ok":1}"#,
            });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );

        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::OK);

        let seen = shared.seen.lock().expect("lock").clone();
        let auths: Vec<_> = seen
            .iter()
            .filter_map(|s| s.authorization.clone())
            .collect();
        assert_eq!(
            auths,
            vec!["Bearer at-a".to_string(), "Bearer at-a".to_string()],
            "retry-after ≤ 5s retries the SAME account"
        );
        let snapshot = state.pool.snapshot();
        assert!(
            snapshot.accounts[0].cooldown_until.is_none(),
            "short wait does not park"
        );
        assert_eq!(state.pool.shared_current(), Some(AccountId("a".into())));
    }

    #[tokio::test]
    async fn first_401_forces_refresh_and_retries_same_account() {
        let shared = MockShared::default();
        // Every request requires the REFRESHED token; the stale one 401s.
        {
            let mut script = shared.script.lock().expect("lock");
            for _ in 0..3 {
                script.push_back(Scripted::RequireBearer {
                    accept: &["at-new"],
                    body: r#"{"ok":1}"#,
                });
            }
        }
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-stale")]);
        state.refresher = Arc::new(crate::proxy::refresh::RefreshCoalescer::with_token_url(
            format!("{upstream}/mock/token"),
        ));
        // Seed a config file so persistence is exercised end-to-end.
        let dir = std::env::temp_dir().join(format!(
            "llmux-fwd-test-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let config_path = dir.join("llmux.json");
        crate::config::save_path(&config_path, &state.config).expect("seed config");
        state.config_path = Some(config_path.clone());

        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::OK);

        let seen = shared.seen.lock().expect("lock").clone();
        let auths: Vec<_> = seen
            .iter()
            .filter_map(|s| s.authorization.clone())
            .collect();
        assert_eq!(
            auths,
            vec!["Bearer at-stale".to_string(), "Bearer at-new".to_string()],
            "401 forced one refresh, then retried the same account"
        );

        // Refreshed tokens persisted via read-merge-write.
        let persisted = crate::config::load_path(&config_path).expect("reload");
        match &persisted.accounts[0].credential {
            AccountCredential::Oauth {
                access_token,
                refresh_token,
                ..
            } => {
                assert_eq!(access_token, "at-new");
                assert_eq!(refresh_token, "rt-new");
            }
            other => panic!("unexpected credential {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn second_401_marks_auth_failed_and_switches() {
        let shared = MockShared::default();
        // Only account b's token is ever accepted: a 401s before AND after
        // its forced refresh.
        {
            let mut script = shared.script.lock().expect("lock");
            for _ in 0..4 {
                script.push_back(Scripted::RequireBearer {
                    accept: &["at-b"],
                    body: r#"{"ok":1}"#,
                });
            }
        }
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );
        state.refresher = Arc::new(crate::proxy::refresh::RefreshCoalescer::with_token_url(
            format!("{upstream}/mock/token"),
        ));

        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::OK);

        let seen = shared.seen.lock().expect("lock").clone();
        let auths: Vec<_> = seen
            .iter()
            .filter_map(|s| s.authorization.clone())
            .collect();
        assert_eq!(
            auths,
            vec![
                "Bearer at-a".to_string(),   // first 401
                "Bearer at-new".to_string(), // refreshed, second 401
                "Bearer at-b".to_string(),   // switched
            ]
        );

        let snapshot = state.pool.snapshot();
        let a = snapshot
            .accounts
            .iter()
            .find(|acct| acct.id.0 == "a")
            .expect("a");
        assert!(!a.healthy, "a marked AuthFailed after the second 401");
        // The refresh worked and the provider still refused the new token:
        // the row names that, not a bare status.
        assert_eq!(
            a.auth_failure.map(|f| f.cause),
            Some(crate::auth_cause::AuthCause::TokenRejected)
        );
        assert_eq!(
            crate::scheduler::select::blocking_reason(
                a,
                crate::scheduler::select::IneligibleReason::AuthUnhealthy,
                &state.select_params(),
                SystemTime::now(),
            ),
            "! 401 token rejected"
        );
        assert_eq!(state.pool.shared_current(), Some(AccountId("b".into())));
    }

    /// An API key is never refreshed: its 401 benches it as `key rejected`,
    /// not as a token the provider refused "after a refresh".
    #[tokio::test]
    async fn api_key_401_is_benched_as_key_rejected() {
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::RequireBearer {
                accept: &["at-b"],
                body: r#"{"ok":1}"#,
            });
        let upstream = spawn_mock(shared.clone()).await;
        // The key is the only account, so the request must try it.
        let key = AccountConfig {
            name: "k".into(),
            credential: AccountCredential::Apikey {
                api_key: "sk-ant-api03-test".into(),
            },
        };
        let state = test_state(&upstream, vec![key]);

        let response = forward(&state, client_request("{}")).await;
        assert_ne!(response.status(), StatusCode::OK);
        assert_eq!(
            shared.seen.lock().expect("lock").len(),
            1,
            "one try, no refresh"
        );

        let snapshot = state.pool.snapshot();
        let k = snapshot
            .accounts
            .iter()
            .find(|acct| acct.id.0 == "k")
            .expect("k");
        assert!(!k.healthy);
        assert_eq!(
            k.auth_failure.map(|f| f.cause),
            Some(crate::auth_cause::AuthCause::KeyRejected)
        );
        assert_eq!(
            crate::scheduler::select::blocking_reason(
                k,
                crate::scheduler::select::IneligibleReason::AuthUnhealthy,
                &state.select_params(),
                SystemTime::now(),
            ),
            "! 401 key rejected"
        );
    }

    /// Exercise the real OAuth HTTP parser and both request-time refresh paths.
    /// Proactive refresh benches only for invalid_grant; a failed forced
    /// refresh follows the existing401 bench policy. Ordinary inference
    /// 404/503 responses keep their relay/transient classification.
    #[tokio::test]
    async fn auth_failure_status_survives_refresh_gateway() {
        for status in [StatusCode::NOT_FOUND, StatusCode::SERVICE_UNAVAILABLE] {
            for (proactive, permanent) in [(true, true), (false, true)] {
                let token_app = Router::new().route(
                    "/token",
                    post(move || async move {
                        (
                            status,
                            if permanent {
                                r#"{"error":"invalid_grant"}"#
                            } else {
                                r#"{"error":"temporarily_unavailable"}"#
                            },
                        )
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                let token_url = format!("http://{}/token", listener.local_addr().expect("addr"));
                let server = tokio::spawn(async move { axum::serve(listener, token_app).await });
                let shared = MockShared::default();
                shared
                    .script
                    .lock()
                    .expect("lock")
                    .push_back(Scripted::RequireBearer {
                        accept: &["at-b"],
                        body: r#"{"ok":1}"#,
                    });
                let upstream = spawn_mock(shared).await;
                let mut a = oauth_account("a", "at-a");
                if proactive {
                    if let AccountCredential::Oauth { expires_at_ms, .. } = &mut a.credential {
                        *expires_at_ms = 1;
                    }
                }
                let mut state = test_state(&upstream, vec![a, oauth_account("b", "at-b")]);
                state.refresher = Arc::new(
                    crate::proxy::refresh::RefreshCoalescer::with_token_url(token_url),
                );
                assert_eq!(
                    forward(&state, client_request("{}")).await.status(),
                    StatusCode::OK
                );
                let snapshot = state.pool.snapshot();
                let a = snapshot.accounts.iter().find(|a| a.id.0 == "a").expect("a");
                assert!(!a.healthy);
                assert_eq!(a.auth_failure_status, Some(status.as_u16()));
                // A bare `invalid_grant` gives no reason: classified as a
                // rejected refresh, never guessed as an expiry.
                assert_eq!(
                    a.auth_failure.map(|f| f.cause),
                    Some(crate::auth_cause::AuthCause::RefreshRejected)
                );
                assert_eq!(
                    crate::scheduler::select::blocking_reason(
                        a,
                        crate::scheduler::select::IneligibleReason::AuthUnhealthy,
                        &state.select_params(),
                        SystemTime::now(),
                    ),
                    format!("! {} refresh rejected", status.as_u16())
                );
                assert_eq!(
                    classify(status, &HeaderMap::new()),
                    if status.is_server_error() {
                        UpstreamSignal::Transient
                    } else {
                        UpstreamSignal::Relay
                    }
                );
                server.abort();
            }
        }
    }

    #[tokio::test]
    async fn forced_refresh_outage_does_not_permanently_exclude_account() {
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let app = Router::new().route(
                "/token",
                post(move || async move { (status, r#"{"error":"temporarily_unavailable"}"#) }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let token_url = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let shared = MockShared::default();
            shared
                .script
                .lock()
                .unwrap()
                .push_back(Scripted::RequireBearer {
                    accept: &[],
                    body: "{}",
                });
            let upstream = spawn_mock(shared).await;
            let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
            state.refresher = Arc::new(crate::proxy::refresh::RefreshCoalescer::with_token_url(
                token_url,
            ));
            assert_eq!(
                forward(&state, client_request("{}")).await.status(),
                StatusCode::BAD_GATEWAY
            );
            let account = state.pool.snapshot().accounts[0].clone();
            assert!(
                account.healthy,
                "transient token endpoint {status} cannot require re-login"
            );
            assert_eq!(account.auth_failure_status, None);
            assert!(state.hub.account_history.snapshot()["a"]
                .iter()
                .any(|event| event.outcome == "transient_failure"
                    && event.http_status == Some(status.as_u16())));
            server.abort();
        }
    }

    /// A tempdir + seeded config file for the tests that must see what
    /// actually reached DISK. Returns (dir, config path).
    fn seeded_config(state: &AppState) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "llmux-relogin-fwd-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let config_path = dir.join("llmux.json");
        crate::config::save_path(&config_path, &state.config).expect("seed config");
        (dir, config_path)
    }

    fn persisted_token(config_path: &std::path::Path, name: &str) -> String {
        let config = crate::config::load_path(config_path).expect("reload config");
        match &config
            .accounts
            .iter()
            .find(|a| a.name == name)
            .expect("account persisted")
            .credential
        {
            AccountCredential::Oauth { access_token, .. } => access_token.clone(),
            other => panic!("unexpected persisted credential {other:?}"),
        }
    }

    fn pool_token(state: &AppState, name: &str) -> String {
        match state.pool.credential(&AccountId(name.into())) {
            Some(AccountCredential::Oauth { access_token, .. }) => access_token,
            other => panic!("unexpected pool credential {other:?}"),
        }
    }

    /// `docs/keys-history/relogin-trace.md` B2 + B3: a re-login lands while a
    /// request is in flight with the credential it retires. The forced refresh
    /// that the resulting 401 triggers started from the RETIRED credential, so
    /// neither the pool nor the config file may end up holding its tokens —
    /// the re-login's credential must survive in BOTH.
    #[tokio::test]
    async fn a_stale_refresh_never_overwrites_a_relogin_in_memory_or_on_disk() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        state.refresher = Arc::new(crate::proxy::refresh::RefreshCoalescer::with_token_url(
            format!("{upstream}/mock/token"),
        ));
        let (dir, config_path) = seeded_config(&state);
        state.config_path = Some(config_path.clone());

        // The re-login: config row replaced AND live roster reloaded, exactly
        // as `AppState::inject_account` does — fired from inside the upstream
        // call that is about to 401.
        let hook_pool = state.pool.clone();
        let hook_path = config_path.clone();
        let hook = Hook(Arc::new(move || {
            let relogged = oauth_account("a", "at-a-relogin");
            crate::config::update_path(&hook_path, |c| {
                c.upsert_account(relogged.clone());
            })
            .expect("re-login write");
            hook_pool.reload_accounts(std::slice::from_ref(&relogged));
        }));
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::RequireBearerAfterHook {
                accept: &["at-a-relogin"],
                body: r#"{"ok":1}"#,
                hook,
            });
            script.push_back(Scripted::RequireBearer {
                accept: &["at-a-relogin"],
                body: r#"{"ok":1}"#,
            });
        }

        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::OK);

        assert_eq!(
            pool_token(&state, "a"),
            "at-a-relogin",
            "the retired credential's refresh must not overwrite the pool"
        );
        assert_eq!(
            persisted_token(&config_path, "a"),
            "at-a-relogin",
            "…nor the config file the re-login just wrote"
        );
        assert!(
            state.pool.snapshot().accounts[0].healthy,
            "the re-logged-in account is never benched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B1: the SECOND 401 (the one that benches) is earned by a credential the
    /// re-login has already retired — it must not bench the account the
    /// re-login healed. The request then succeeds on the new credential.
    #[tokio::test]
    async fn a_stale_401_does_not_bench_an_account_that_just_re_logged_in() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        state.refresher = Arc::new(crate::proxy::refresh::RefreshCoalescer::with_token_url(
            format!("{upstream}/mock/token"),
        ));

        let hook_pool = state.pool.clone();
        let hook = Hook(Arc::new(move || {
            hook_pool.reload_accounts(&[oauth_account("a", "at-a-relogin")]);
        }));
        {
            let mut script = shared.script.lock().expect("lock");
            // 1. at-a → 401 (forces a refresh to at-new).
            script.push_back(Scripted::RequireBearer {
                accept: &["at-a-relogin"],
                body: r#"{"ok":1}"#,
            });
            // 2. at-new → 401, and the re-login lands during THIS call: the
            //    refreshed credential is retired before its failure returns.
            script.push_back(Scripted::RequireBearerAfterHook {
                accept: &["at-a-relogin"],
                body: r#"{"ok":1}"#,
                hook,
            });
            // 3. the retry leases the re-login credential and succeeds.
            script.push_back(Scripted::RequireBearer {
                accept: &["at-a-relogin"],
                body: r#"{"ok":1}"#,
            });
        }

        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::OK);

        assert!(
            state.pool.snapshot().accounts[0].healthy,
            "a 401 from the retired credential must not bench the re-login"
        );
        assert_eq!(pool_token(&state, "a"), "at-a-relogin");
        let auths: Vec<_> = shared
            .seen
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|s| s.authorization.clone())
            .collect();
        assert_eq!(
            auths,
            vec![
                "Bearer at-a".to_string(),
                "Bearer at-new".to_string(),
                "Bearer at-a-relogin".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn exhausted_pool_returns_429_with_soonest_reset() {
        let upstream = "http://127.0.0.1:9"; // never reached
        let state = test_state(upstream, vec![oauth_account("a", "at-a")]);
        state.pool.record_429(
            &AccountId("a".into()),
            Some(Duration::from_secs(1800)),
            SystemTime::now(),
        );

        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after: u64 = response
            .headers()
            .get("retry-after")
            .expect("retry-after header")
            .to_str()
            .expect("ascii")
            .parse()
            .expect("seconds");
        assert!(
            (1790..=1800).contains(&retry_after),
            "retry-after ≈ soonest reset, got {retry_after}"
        );
        let body = response_body(response).await;
        let value: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["error"]["type"], "rate_limit_error");
    }

    #[tokio::test]
    async fn headerless_fable_429_burst_returns_transient_502_not_window_retry() {
        // Issue #71 regression: one Fable request walks every eligible
        // account, each answering a header-LESS 429 (transient burst). The
        // scoped parks last 8s — the client must get the prompt-retry
        // transient 502, NEVER a 429 whose retry-after points at a quota
        // window reset (the observed 2160s/1251s aborts).
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::Rate { retry_after: None });
            script.push_back(Scripted::Rate { retry_after: None });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );
        let response = forward(
            &state,
            client_request(r#"{"model":"claude-fable-5","max_tokens":1}"#),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_GATEWAY,
            "cooldown-blocked pool must answer the transient 502, not 429"
        );
        assert!(
            response.headers().get("retry-after").is_none(),
            "no fabricated window-scale retry-after"
        );
        let body = response_body(response).await;
        let text = String::from_utf8_lossy(&body).into_owned();
        assert!(
            text.contains("temporarily rate-limiting"),
            "transient wording expected, got: {text}"
        );
    }

    #[test]
    fn exhaust_park_policy_parks_within_budget_only() {
        // Imminent recovery, budget untouched → park (issue #71 F5).
        assert!(should_park_exhausted(
            Duration::from_secs(2),
            Duration::ZERO
        ));
        // Consecutive parks keep going while the accumulated time stays under
        // the budget — this is the 2026-07-10 incident fix (one park is not
        // enough when a burst frees accounts one by one). Boundary: a park that
        // lands the accumulated total EXACTLY on the budget is still allowed
        // (17s + 3s == 20s).
        assert!(should_park_exhausted(
            MAX_EXHAUST_PARK,
            EXHAUST_PARK_BUDGET - MAX_EXHAUST_PARK
        ));
        // But 1ms of overshoot is refused — the budget is a hard cap on TOTAL
        // parked time, checked BEFORE the sleep (MUST-FIX ①): starting this 3s
        // park would push the total to 20s + 1ms.
        assert!(!should_park_exhausted(
            MAX_EXHAUST_PARK,
            EXHAUST_PARK_BUDGET - MAX_EXHAUST_PARK + Duration::from_millis(1)
        ));
        // With only 1ms of budget left, a full 3s park overshoots and is
        // refused (this assertion was TRUE under the pre-check-order bug, which
        // let the worst-case total reach ~23s).
        assert!(!should_park_exhausted(
            MAX_EXHAUST_PARK,
            EXHAUST_PARK_BUDGET - Duration::from_millis(1)
        ));
        // Budget spent → the transient 502 fallback, exactly as before.
        assert!(!should_park_exhausted(
            Duration::from_secs(1),
            EXHAUST_PARK_BUDGET
        ));
        assert!(!should_park_exhausted(
            Duration::from_millis(100),
            EXHAUST_PARK_BUDGET + Duration::from_secs(5)
        ));
        // Recovery not imminent → 502 regardless of remaining budget.
        assert!(!should_park_exhausted(
            MAX_EXHAUST_PARK + Duration::from_millis(1),
            Duration::ZERO
        ));
    }

    #[test]
    fn swept_park_policy_paces_within_budget_then_refuses() {
        // 2026-07-13T23:01Z incident: a completed retry-after-less 429 sweep
        // paces for `sweep_park_duration()` — the 8s DEFAULT_HEURISTIC_COOLDOWN
        // plus the 50ms SWEEP_PARK_CLOCK_MARGIN (issue #199) = 8.05s. The budget
        // cutoff is unit-tested here so the 20s EXHAUST_PARK_BUDGET reject is
        // proven WITHOUT three real 8s sleeps in an e2e test.
        // First two parks fit (0+8.05 = 8.05, 8.05+8.05 = 16.1 ≤ 20).
        assert!(should_park_swept(Duration::ZERO));
        assert!(should_park_swept(sweep_park_duration()));
        // Boundary: a park landing the total EXACTLY on the budget is allowed
        // (11.95s + 8.05s == 20s).
        assert!(should_park_swept(
            EXHAUST_PARK_BUDGET - sweep_park_duration()
        ));
        // 1ms of overshoot is refused — the budget is a hard, pre-checked cap
        // on TOTAL parked time (not clamped): starting this park would push the
        // total past 20s.
        assert!(!should_park_swept(
            EXHAUST_PARK_BUDGET - sweep_park_duration() + Duration::from_millis(1)
        ));
        // A third park (16.1s already parked → 24.15s) overshoots → transient 502.
        assert!(!should_park_swept(sweep_park_duration() * 2));
        assert!(!should_park_swept(EXHAUST_PARK_BUDGET));
    }

    #[test]
    fn swept_park_refuses_when_mixed_parks_leave_less_than_a_full_sweep_park() {
        // Issue #199 follow-up: `exhaust_parked` is SHARED by the cooldown-blocked
        // grace parks (`should_park_exhausted`, any length up to MAX_EXHAUST_PARK)
        // and the completed-sweep parks, so `already` can land anywhere — here
        // in (11.95s, 12s]. A sweep park lasts `sweep_park_duration()` (8.05s),
        // so starting one from there would end at 20.001s-20.05s, past the 20s
        // hard cap. A check against the bare 8s cooldown admitted it.
        //   sweep park (8.05s) + grace park (3s) + grace park (0.901s) = 11.951s
        let just_inside = sweep_park_duration() + MAX_EXHAUST_PARK + Duration::from_millis(901);
        assert!(
            just_inside + sweep_park_duration() > EXHAUST_PARK_BUDGET,
            "precondition: this park would overshoot the budget"
        );
        assert!(
            !should_park_swept(just_inside),
            "already={just_inside:?}: a {:?} park would end past the {EXHAUST_PARK_BUDGET:?} cap",
            sweep_park_duration()
        );
        //   sweep park (8.05s) + grace park (3s) + grace park (0.95s) = 12s
        let upper_edge = sweep_park_duration() + MAX_EXHAUST_PARK + Duration::from_millis(950);
        assert_eq!(upper_edge, Duration::from_secs(12));
        assert!(
            !should_park_swept(upper_edge),
            "already={upper_edge:?}: a {:?} park would end past the {EXHAUST_PARK_BUDGET:?} cap",
            sweep_park_duration()
        );
    }

    #[test]
    fn sweep_park_outlasts_heuristic_cooldown_despite_wall_clock_lag() {
        // Issue #199: the heuristic cooldown a 429 records expires on the WALL
        // clock (`cooldown_until = now + DEFAULT_HEURISTIC_COOLDOWN`, compared
        // against `SystemTime::now()` after the park), but the sweep park
        // sleeps on the MONOTONIC clock. Measured on the dev Mac 2026-10-14 the
        // wall clock advanced ~108us LESS than the monotonic clock per 8s, so a
        // park of exactly the cooldown woke into a still-cooling account and
        // `non_fable_429_sweep_exhausts_park_budget_then_transient_502` saw 4
        // upstream attempts instead of 6. Invariant: after a sweep park, even a
        // wall clock that lags by 500us (~4x the measured lag) has passed the
        // cooldown the park was waiting for.
        let state = test_state(
            "http://127.0.0.1:9", // never reached: no request is forwarded
            vec![oauth_account("a", "at-a")],
        );
        let params = state.select_params();
        let recorded_at = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        // The exact call the sweep path makes on a retry-after-less 429.
        state.pool.record_429_classified(
            &AccountId("a".into()),
            None,
            Some("claude-opus-4-8"),
            recorded_at,
        );
        let park = sweep_park_duration();
        let wall_at_wake = recorded_at + park - Duration::from_micros(500);
        let snapshot = state.pool.snapshot();
        let account = snapshot
            .accounts
            .iter()
            .find(|a| a.id == AccountId("a".into()))
            .expect("account a");
        // Negative control: 1ms before the cooldown expires the same account
        // is still cooling, so the assertion below cannot pass merely because
        // the 429 was never recorded or the cooldown gate never fires.
        let before_expiry = recorded_at + DEFAULT_HEURISTIC_COOLDOWN - Duration::from_millis(1);
        assert_eq!(
            select::eligibility(account, &params, before_expiry, false),
            Some(select::IneligibleReason::CoolingDown),
            "the recorded heuristic cooldown must still gate 1ms before it expires"
        );
        assert_eq!(
            select::eligibility(account, &params, wall_at_wake, false),
            None,
            "a sweep park of {park:?} must outlast the {DEFAULT_HEURISTIC_COOLDOWN:?} \
             heuristic cooldown even when the wall clock lags the monotonic clock by 500us"
        );
    }

    #[tokio::test]
    async fn fable_429_burst_rides_out_consecutive_grace_parks_to_200() {
        // 2026-07-10 incident regression: under an org-level 429 burst the
        // fable-scoped cooldowns free account by account, so ONE grace park
        // wakes into a still-parked pool. The old one-shot `parked_exhausted`
        // bool then answered the transient 502; the park BUDGET must instead
        // keep waiting (each park ≤ MAX_EXHAUST_PARK, total ≤
        // EXHAUST_PARK_BUDGET) until an account frees and the request ends 200.
        //
        // Timeline (parks backdated so each remaining wait is ~1s):
        //   t≈0   both accounts fable-parked → exhaustion → grace park #1 (~1s)
        //   t≈1   a frees → leased → upstream 429s again (burst not over) →
        //         a re-parked 8s → exhaustion again → grace park #2 (~1s)
        //         [before the fix: 502 HERE — the one-shot park was spent]
        //   t≈2   b frees → leased → upstream 200 → request succeeds.
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            // Round-2 429 for the first account to free; the script then
            // empties and the mock's default 200 serves the third attempt.
            script.push_back(Scripted::Rate { retry_after: None });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );
        // Backdate the burst's first sweep: fable-scoped parks are 8s long
        // (DEFAULT_HEURISTIC_COOLDOWN), so recording them 7s/6s in the past
        // leaves ~1s/~2s remaining — both within MAX_EXHAUST_PARK.
        let now = SystemTime::now();
        state.pool.record_429_classified(
            &AccountId("a".into()),
            None,
            Some("claude-fable-5"),
            now - Duration::from_secs(7),
        );
        state.pool.record_429_classified(
            &AccountId("b".into()),
            None,
            Some("claude-fable-5"),
            now - Duration::from_secs(6),
        );

        let started = std::time::Instant::now();
        let response = forward(
            &state,
            client_request(r#"{"model":"claude-fable-5","max_tokens":1}"#),
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "consecutive grace parks must ride out the burst, not 502"
        );
        assert!(
            elapsed >= Duration::from_millis(1_800),
            "both parks were actually waited out (~1s + ~1s), took {elapsed:?}"
        );
        // a freed first and 429'd (round 2 of the burst); b served the 200.
        let seen: Vec<String> = shared
            .seen
            .lock()
            .expect("seen lock")
            .iter()
            .filter_map(|s| s.authorization.clone())
            .collect();
        assert_eq!(
            seen,
            vec!["Bearer at-a".to_string(), "Bearer at-b".to_string()],
            "park #1 → a retried (429), park #2 → b served"
        );
    }

    #[tokio::test]
    async fn non_fable_opus_429_burst_paces_on_cooldown_then_200_not_instant_502() {
        // 2026-07-13T23:01Z incident: a NON-Fable request (claude-opus-4-8)
        // records ACCOUNT-WIDE heuristic cooldowns on a retry-after-less 429,
        // but `heuristic_degraded_mode_in` keeps leasing straight through them, so
        // the pool never reaches CooldownBlocked exhaustion and the #83
        // grace-park budget is unreachable. Production saw one opus-4-8 request
        // sweep 8 accounts 13× in ~8s and 502 the client, while the upstream
        // burst cleared ~20-30s later (a wait would have returned 200).
        //
        // The fix: once the request has 429-swept every in-scope candidate
        // (here both accounts) it paces for `sweep_park_duration()` — the 8s
        // DEFAULT_HEURISTIC_COOLDOWN plus the 50ms SWEEP_PARK_CLOCK_MARGIN —
        // instead of hammering, then reprobes into the recovered pool → 200.
        //   attempt 1: a → 429 (heuristic cooldown), swept={a}, b still free
        //   attempt 2: b → 429 (heuristic cooldown), swept={a,b} == whole pool
        //              → pace 8s + 50ms margin (switch counter reset so the
        //              reprobe isn't cap-killed)
        //   attempt 3: script empty → default 200 (burst cleared). Stickiness
        //              keeps the reprobe on b (the last-leased, now-eligible
        //              account) — the load-bearing facts are that both were
        //              swept first and the reprobe served a 200, not which of
        //              the two eligible accounts it stuck to.
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::Rate { retry_after: None });
            script.push_back(Scripted::Rate { retry_after: None });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );

        let started = std::time::Instant::now();
        let response = forward(
            &state,
            client_request(r#"{"model":"claude-opus-4-8","max_tokens":1}"#),
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "swept pool must pace on the cooldown and reprobe to 200, not instant 502"
        );
        assert!(
            elapsed >= Duration::from_millis(7_500),
            "the request waited out ~one heuristic cooldown (~8s), took {elapsed:?}"
        );
        let seen: Vec<String> = shared
            .seen
            .lock()
            .expect("seen lock")
            .iter()
            .filter_map(|s| s.authorization.clone())
            .collect();
        assert_eq!(
            seen.len(),
            3,
            "two 429 sweep hops + one reprobe, got {seen:?}"
        );
        assert_eq!(
            &seen[..2],
            &["Bearer at-a".to_string(), "Bearer at-b".to_string()],
            "attempts 1-2 swept the whole pool (both 429) before any park"
        );
        assert!(
            seen[2] == "Bearer at-a" || seen[2] == "Bearer at-b",
            "the post-park reprobe hit one of the recovered accounts, got {:?}",
            seen[2]
        );
    }

    #[tokio::test]
    async fn concurrent_non_fable_429_bursts_stay_within_aggregate_attempt_cap() {
        // gpt56 MUST-FIX: the sweep-pacing must not AMPLIFY load under
        // concurrency. Three non-Fable (opus-4-8) requests hit the same
        // 2-account pool while it is bursting; each must sweep at most one lap
        // (2 accounts) and reprobe once, so the aggregate upstream attempt
        // count stays bounded (no thundering herd of retries) and every request
        // still rides the burst out to 200. Interleaving is nondeterministic,
        // so ONLY the aggregate cap + all-200 are asserted, never per-request
        // ordering.
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            // Enough 429s to 429 every sweep hop across all three requests
            // (3 requests × 2-account sweep = 6); the script then empties and
            // the default 200 serves each request's reprobe.
            for _ in 0..6 {
                script.push_back(Scripted::Rate { retry_after: None });
            }
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );

        let started = std::time::Instant::now();
        let (r1, r2, r3) = tokio::join!(
            forward(
                &state,
                client_request(r#"{"model":"claude-opus-4-8","max_tokens":1}"#),
            ),
            forward(
                &state,
                client_request(r#"{"model":"claude-opus-4-8","max_tokens":1}"#),
            ),
            forward(
                &state,
                client_request(r#"{"model":"claude-opus-4-8","max_tokens":1}"#),
            ),
        );
        let elapsed = started.elapsed();

        for (i, r) in [&r1, &r2, &r3].iter().enumerate() {
            assert_eq!(
                r.status(),
                StatusCode::OK,
                "request {i} must ride the burst out to 200, not 502"
            );
        }
        let attempts = shared.seen.lock().expect("seen lock").len();
        assert!(
            attempts <= 9,
            "aggregate upstream attempts must stay bounded (≤ 3×sweep(2) + 3×probe(1) = 9); \
             a hammer would blow far past this. got {attempts}"
        );
        assert!(
            elapsed <= Duration::from_secs(25),
            "pacing (not hammering) must not stall the batch, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn non_fable_429_sweep_exhausts_park_budget_then_transient_502() {
        // gpt56 nice-to-have: the second-park → budget-reject state machine for
        // a single non-Fable request whose burst OUTLASTS the park budget.
        //   att1,2:  a→429, b→429  → whole pool swept  → park #1 (+8.05s,
        //            check 0+8.05≤20)
        //   att3,4:  b→429, a→429  → whole pool swept  → park #2 (+8.05s,
        //            check 8.05+8.05≤20)
        //   att5,6:  a→429, b→429  → whole pool swept  → park #3 REFUSED
        //            (16.1+8.05 = 24.15 > 20 budget) → deliberate transient 502.
        //
        // NB: a park lasts `sweep_park_duration()` — the 8s cooldown it records
        // plus SWEEP_PARK_CLOCK_MARGIN (50ms) — so BOTH accounts' wall-clock
        // cooldowns expire during the monotonic sleep even though the wall
        // clock lags it (issue #199: an exact-8s park sometimes woke with the
        // second account still cooling, and this test saw 4 attempts). The
        // post-park reprobe therefore re-cools ONE account (still eligible),
        // then must switch to re-cool the OTHER before `heuristic_degraded_mode_in`
        // re-engages and the sweep is re-detected. So each re-establishment is
        // TWO upstream attempts, not one → 6 total attempts across 2 real parks,
        // not the 4 a "one-probe-per-park" model would predict.
        //
        // Uses REAL time (~16s): paused-time (`start_paused`) is flaky in
        // combination with the real-TCP mock upstream (the sleep advances
        // instantly but the socket round-trips don't), so we accept the wall
        // clock here rather than fight that interaction.
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            // 3 sweep laps × 2 accounts = 6 429s; the request 502s on the 3rd
            // (budget-refused) sweep completion, so no Ok is ever reached.
            for _ in 0..6 {
                script.push_back(Scripted::Rate { retry_after: None });
            }
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );

        let started = std::time::Instant::now();
        let response = forward(
            &state,
            client_request(r#"{"model":"claude-opus-4-8","max_tokens":1}"#),
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(
            response.status(),
            StatusCode::BAD_GATEWAY,
            "a burst that outlasts the park budget must fall back to the transient 502"
        );
        assert!(
            response.headers().get("retry-after").is_none(),
            "no fabricated window-scale retry-after on the transient fallback"
        );
        let attempts = shared.seen.lock().expect("seen lock").len();
        assert_eq!(
            attempts, 6,
            "3 two-hop sweep laps (each park expires both cooldowns); the 3rd \
             lap's completion is budget-refused before any further upstream call"
        );
        assert!(
            elapsed >= Duration::from_millis(15_500),
            "two full 8s parks were actually waited out (~16s), took {elapsed:?}"
        );
    }

    #[test]
    fn heuristic_429_lockout_still_leases_an_account_not_a_hard_refuse() {
        // The bug: a retry-after-less (Heuristic) 429 burst parks the WHOLE
        // pool, after which every request used to get a hard local 429 for the
        // full park (the lockout). With degraded-mode selection the next
        // request must still acquire a lease — the soonest-freed account.
        let upstream = "http://127.0.0.1:9"; // never reached by acquire_lease
        let state = test_state(
            upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );
        let params = state.select_params();
        let now = SystemTime::now();
        // Both accounts parked by retry-after-LESS 429s (Heuristic cooldowns).
        state.pool.record_429(&AccountId("a".into()), None, now);
        state.pool.record_429(&AccountId("b".into()), None, now);

        // Degraded mode: a lease is still granted (no hard pool refuse).
        let lease = acquire_lease(&state, None, &params, select::RequestScope::NonFable)
            .expect("degraded mode must still lease an account");
        // It is one of the two parked accounts (the soonest-freed; here both
        // were parked at the same instant so the stable id tiebreak picks "a").
        assert_eq!(lease.account_id(), &AccountId("a".into()));
        drop(lease);

        // Contrast: a retry-after (RetryAfter) park on BOTH is a real quota
        // signal — it must STILL hard-refuse, not degrade.
        let state2 = test_state(
            upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );
        state2
            .pool
            .record_429(&AccountId("a".into()), Some(Duration::from_secs(120)), now);
        state2
            .pool
            .record_429(&AccountId("b".into()), Some(Duration::from_secs(120)), now);
        assert!(
            acquire_lease(
                &state2,
                None,
                &state2.select_params(),
                select::RequestScope::NonFable
            )
            .is_err(),
            "RetryAfter parks are a real quota signal and must NOT be bypassed"
        );
    }

    #[test]
    fn degraded_mode_does_not_bypass_7d_ceiling_via_sticky_current() {
        // Regression: in heuristic-degraded mode `acquire_lease` used to try the
        // sticky fast-path FIRST. `lease_in` ignores the 7d ceiling for the
        // sticky current and, in degraded mode, also drops the Heuristic cooldown
        // gate — so a current that is BOTH Heuristic-cooled AND over its quota
        // got re-leased, bypassing the ceiling `pick` enforces and never reaching
        // the soonest-freed ranking. The fix routes degraded selection through
        // `pick`, which gates 7d and picks the quota-clean soonest-freed peer.
        let upstream = "http://127.0.0.1:9"; // never reached by acquire_lease
        let state = test_state(
            upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );
        let params = state.select_params();
        let now = SystemTime::now();

        // `test_state` ran one evaluate over cold/healthy accounts → stable id
        // order makes "a" the sticky current.
        assert_eq!(
            state.pool.shared_current(),
            Some(AccountId("a".into())),
            "a is the sticky current"
        );

        // a: over its 7d ceiling (0.995 > 0.99), window live (resets in 1h)
        // and fresh (record_headers stamps fetched_at = now, so not stale).
        let over_7d = rl_headers::ParsedRateLimitHeaders {
            seven_day: Some(rl_headers::WindowReading {
                utilization: 0.995,
                resets_at: now + Duration::from_secs(3600),
            }),
            ..Default::default()
        };
        state
            .pool
            .record_headers(&AccountId("a".into()), &over_7d, now);

        // Both parked by retry-after-LESS 429s (Heuristic cooldowns), so the
        // group is locked out. Only b is heuristic-ONLY-blocked (quota-clean),
        // which is what arms degraded mode; a is also over real quota.
        state.pool.record_429(&AccountId("a".into()), None, now);
        state.pool.record_429(&AccountId("b".into()), None, now);

        // Acquisition must NOT re-lease the over-quota sticky current "a"; it
        // must serve the quota-clean, heuristic-only peer "b" that `pick` ranks.
        let lease = acquire_lease(&state, None, &params, select::RequestScope::NonFable)
            .expect("degraded mode must lease the quota-clean soonest-freed account");
        assert_eq!(
            lease.account_id(),
            &AccountId("b".into()),
            "7d ceiling is NOT bypassed: the over-quota current 'a' is skipped, \
             selection goes through pick and serves quota-clean 'b'"
        );
    }

    #[tokio::test]
    async fn sse_stream_is_byte_identical_and_usage_recorded() {
        // Includes a malformed event — bytes must still pass through 1:1.
        const SSE_BODY: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\ndata: {malformed json\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n";
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::OkSse { body: SSE_BODY });
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(&upstream, vec![oauth_account("a", "at-a")]);

        let response = forward(&state, client_request(r#"{"stream":true}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .expect("content-type"),
            "text/event-stream"
        );
        let body = response_body(response).await;
        assert_eq!(body, SSE_BODY.as_bytes(), "SSE passthrough byte-identical");

        // The finish hook runs after the last chunk; poll briefly.
        let account = AccountId("a".into());
        let mut totals = state.totals.get(&account);
        for _ in 0..50 {
            if totals.requests > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            totals = state.totals.get(&account);
        }
        assert_eq!(totals.requests, 1);
        assert_eq!(totals.input_tokens, 25);
        assert_eq!(totals.output_tokens, 42);
    }

    /// #283 end to end through the proxy: a JSON and a streamed refusal before
    /// any output in an unbilled category are recorded as unbilled refusals
    /// (their tokens kept); a billed category is not.
    #[tokio::test]
    async fn unbilled_refusals_are_marked_on_the_finished_event() {
        const JSON_CYBER: &str = r#"{"id":"msg_1","type":"message","model":"claude-fable-5-2","content":[],"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber","explanation":null},"usage":{"input_tokens":412,"output_tokens":0}}"#;
        const SSE_CYBER: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-fable-5-2\",\"usage\":{\"input_tokens\":300,\"output_tokens\":0}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"type\":\"refusal\",\"category\":\"cyber\"}},\"usage\":{\"output_tokens\":0}}\n\n";
        const JSON_BIO: &str = r#"{"id":"msg_2","type":"message","model":"claude-fable-5-2","content":[],"stop_reason":"refusal","stop_details":{"type":"refusal","category":"bio","explanation":null},"usage":{"input_tokens":500,"output_tokens":0}}"#;
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::Ok { body: JSON_CYBER });
            script.push_back(Scripted::OkSse { body: SSE_CYBER });
            script.push_back(Scripted::Ok { body: JSON_BIO });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        state.events = Some(tx);
        for body in [
            r#"{"model":"claude-fable-5-2"}"#,
            r#"{"model":"claude-fable-5-2","stream":true}"#,
            r#"{"model":"claude-fable-5-2"}"#,
        ] {
            let response = forward(&state, client_request(body)).await;
            let _ = response_body(response).await;
            // The stream's finish hook runs after its last chunk.
            let finished = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match rx.recv().await {
                        Some(ActivityEvent::RequestFinished {
                            tokens,
                            price_class,
                            ..
                        }) => return Some((tokens, price_class)),
                        Some(_) => continue,
                        None => return None,
                    }
                }
            })
            .await
            .expect("finished in time")
            .expect("a finished event");
            let (tokens, class) = finished;
            let input = tokens.map(|t| t.input).unwrap_or(0);
            match input {
                412 | 300 => assert_eq!(
                    class,
                    crate::pricing::PriceClass::UNBILLED,
                    "cyber refusal ({input} input tokens)"
                ),
                500 => assert_eq!(class, crate::pricing::PriceClass::STANDARD, "bio is billed"),
                other => panic!("unexpected request with {other} input tokens"),
            }
        }
    }

    /// Claude fast mode and US-only inference reach the finished event from
    /// the served usage: `fast` is the served speed (Claude requests were
    /// always recorded `false` before), the class carries the US mark.
    #[tokio::test]
    async fn the_served_claude_speed_and_geo_reach_the_finished_event() {
        const JSON_FAST_US: &str = r#"{"id":"msg_1","type":"message","model":"claude-opus-5-5","content":[],"stop_reason":"end_turn","usage":{"input_tokens":8,"output_tokens":12,"speed":"fast","inference_geo":"us"}}"#;
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::Ok { body: JSON_FAST_US });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        state.events = Some(tx);
        let response = forward(&state, client_request(r#"{"model":"claude-opus-5-5"}"#)).await;
        let _ = response_body(response).await;
        let (fast, class) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(ActivityEvent::RequestFinished {
                        fast, price_class, ..
                    }) => return Some((fast, price_class)),
                    Some(_) => continue,
                    None => return None,
                }
            }
        })
        .await
        .expect("in time")
        .expect("finished");
        assert_eq!(fast, Some(true));
        assert!(class.us_inference, "{class:?}");
    }

    /// Drive one JSON request through the proxy and return its finished
    /// event, classified as the dashboard hub records it.
    async fn finished_through_proxy(response: &'static str, request: &str) -> ActivityEvent {
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::Ok { body: response });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        state.events = Some(tx);
        let reply = forward(&state, client_request(request)).await;
        let _ = response_body(reply).await;
        let mut event = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(event @ ActivityEvent::RequestFinished { .. }) => return Some(event),
                    Some(_) => continue,
                    None => return None,
                }
            }
        })
        .await
        .expect("in time")
        .expect("finished");
        crate::pricing::classify_finished(&mut event, SystemTime::now());
        event
    }

    /// #278 review: US-only inference covers every inference of the request
    /// ("1.1x the standard rate across all token pricing categories",
    /// manage-claude/data-residency, read 2026-11-12) — its advisor call
    /// too. A US-only Opus 5.5 request whose Fable 5.2 advisor read 100k and
    /// wrote 1k tokens prices the advisor at 1.1x: $0.924, not $0.84.
    #[tokio::test]
    async fn a_us_only_request_carries_its_geography_into_its_sub_usage() {
        const BODY: &str = r#"{"id":"msg_1","type":"message","model":"claude-opus-5-5","content":[],"stop_reason":"end_turn","usage":{"input_tokens":1000,"output_tokens":100,"inference_geo":"us","iterations":[{"type":"message","input_tokens":1000,"output_tokens":100},{"type":"advisor_message","model":"claude-fable-5-2","input_tokens":100000,"output_tokens":1000}]}}"#;
        let event = finished_through_proxy(BODY, r#"{"model":"claude-opus-5-5"}"#).await;
        let ActivityEvent::RequestFinished {
            sub_usage,
            price_class,
            tokens: Some(tokens),
            ..
        } = &event
        else {
            panic!("finished");
        };
        assert!(price_class.us_inference);
        assert_eq!(sub_usage.len(), 1);
        assert!(sub_usage[0].price_class.us_inference, "{:?}", sub_usage[0]);
        let none = std::collections::HashMap::new();
        let advisor = crate::pricing::class_cost(
            "claude",
            "claude-fable-5-2",
            sub_usage[0].price_class,
            &sub_usage[0].tokens,
            &none,
        )
        .expect("priced");
        assert!((advisor - 0.924).abs() < 1e-9, "advisor {advisor}");
        let request = crate::pricing::request_cost_usd(
            "claude",
            "claude-opus-5-5",
            *price_class,
            tokens,
            sub_usage,
            &none,
        );
        let executor = (1_000.0 * 4.0 + 100.0 * 20.0) / 1e6 * 1.1;
        assert!(
            (request - (executor + 0.924)).abs() < 1e-9,
            "request {request}"
        );
        // Through every aggregate of the hub: the model rows add up to it.
        let hub = crate::dashboard::DashboardHub::default();
        hub.apply_event(event.clone(), SystemTime::now());
        let view = hub.view(SystemTime::now());
        let rows: f64 = view
            .model_usage
            .iter()
            .map(|m| {
                crate::pricing::aggregate_cost_usd(
                    &m.group,
                    &m.model,
                    &m.token_counts(),
                    &m.classes,
                    &none,
                )
            })
            .sum();
        assert!((rows - request).abs() < 1e-9, "rows {rows} != {request}");
    }

    /// #278 review: each fallback attempt runs at its own speed — "Each
    /// entry names a `model` and can override ... `speed` for that attempt
    /// only" (build-with-claude/refusals-and-fallback, read 2026-11-12). The
    /// declined attempt of the requested model ran at the request's `speed`;
    /// the top-level `usage.speed` is the served attempt's.
    #[tokio::test]
    async fn each_fallback_attempt_is_priced_at_its_own_speed() {
        // Standard declined + fast served: the fallback entry asks for fast.
        const STANDARD_THEN_FAST: &str = r#"{"id":"msg_1","type":"message","model":"claude-opus-5-5","content":[{"type":"fallback","from":{"model":"claude-fable-5-2"},"to":{"model":"claude-opus-5-5"},"trigger":{"type":"refusal","category":"cyber"}}],"stop_reason":"end_turn","usage":{"input_tokens":500,"output_tokens":50,"speed":"fast","iterations":[{"type":"message","model":"claude-fable-5-2","input_tokens":500,"output_tokens":7},{"type":"fallback_message","model":"claude-opus-5-5","input_tokens":500,"output_tokens":50}]}}"#;
        let event = finished_through_proxy(
            STANDARD_THEN_FAST,
            r#"{"model":"claude-fable-5-2","fallbacks":[{"model":"claude-opus-5-5","speed":"fast"}]}"#,
        )
        .await;
        let ActivityEvent::RequestFinished {
            fast, sub_usage, ..
        } = &event
        else {
            panic!("finished");
        };
        assert_eq!(*fast, Some(true), "the served attempt ran fast");
        assert_eq!(sub_usage.len(), 1, "the declined attempt streamed output");
        assert!(!sub_usage[0].price_class.fast, "it ran at standard speed");
        // Fast declined + standard served: the request asks for fast, the
        // fallback entry overrides it to standard.
        const FAST_THEN_STANDARD: &str = r#"{"id":"msg_2","type":"message","model":"claude-opus-5-5","content":[{"type":"fallback","from":{"model":"claude-fable-5-2"},"to":{"model":"claude-opus-5-5"},"trigger":{"type":"refusal","category":"cyber"}}],"stop_reason":"end_turn","usage":{"input_tokens":500,"output_tokens":50,"speed":"standard","iterations":[{"type":"message","model":"claude-fable-5-2","input_tokens":500,"output_tokens":7},{"type":"fallback_message","model":"claude-opus-5-5","input_tokens":500,"output_tokens":50}]}}"#;
        let event = finished_through_proxy(
            FAST_THEN_STANDARD,
            r#"{"model":"claude-fable-5-2","speed":"fast","fallbacks":[{"model":"claude-opus-5-5","speed":"standard"}]}"#,
        )
        .await;
        let ActivityEvent::RequestFinished {
            fast, sub_usage, ..
        } = &event
        else {
            panic!("finished");
        };
        assert_eq!(*fast, Some(false), "the served attempt ran standard");
        assert!(
            sub_usage[0].price_class.fast,
            "the declined attempt ran fast"
        );
        // An iteration entry that reports its own speed wins.
        const REPORTED: &str = r#"{"id":"msg_3","type":"message","model":"claude-opus-5-5","content":[],"stop_reason":"end_turn","usage":{"input_tokens":500,"output_tokens":50,"speed":"standard","iterations":[{"type":"message","model":"claude-fable-5-2","input_tokens":500,"output_tokens":7,"speed":"fast"},{"type":"fallback_message","model":"claude-opus-5-5","input_tokens":500,"output_tokens":50}]}}"#;
        let event = finished_through_proxy(REPORTED, r#"{"model":"claude-fable-5-2"}"#).await;
        let ActivityEvent::RequestFinished { sub_usage, .. } = &event else {
            panic!("finished");
        };
        assert!(sub_usage[0].price_class.fast, "the entry's own speed");
    }

    /// Drive `sse::transform_body` with a REAL HTTP response (the scripted
    /// mock) through the REAL codex converter and capture what `finish`
    /// receives — the integration chain the closures build RequestFinished
    /// from (review MUST-FIX 4).
    async fn run_transform(
        body: String,
        drop_client: bool,
    ) -> (crate::proxy::sse::StreamTiming, bool, Option<String>, bool) {
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::OkSseOwned { body });
        let upstream = spawn_mock(shared.clone()).await;
        let client = reqwest::Client::new();
        let response = client
            .get(format!("{upstream}/v1/responses"))
            .send()
            .await
            .expect("mock reachable");
        let converter = crate::provider::responses::ResponsesSseConverter::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let body = crate::proxy::sse::transform_body(
            response,
            converter,
            BODY_LOG_LIMIT,
            0,
            |_: &str| {},
            move |_usage, _cap, _raw, _up, error, converter, client_gone, timing| {
                let _ = tx.send((
                    timing,
                    client_gone,
                    converter.error_message().map(str::to_string),
                    error.is_some(),
                ));
            },
        );
        if drop_client {
            drop(body); // client walks away → tx.send fails inside the pump
        } else {
            let _ = axum::body::to_bytes(body, usize::MAX).await;
        }
        tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("finish ran")
            .expect("finish delivered")
    }

    #[tokio::test]
    async fn transform_pump_latches_thinking_first_ttft_and_gen_span() {
        // Codex wire: reasoning summary delta arrives FIRST — it must latch
        // first_content (thinking counts) and yield a positive gen span at
        // upstream EOF, with no failure signals.
        let body = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\nevent: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"hm\"}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":7}}}\n\n".to_string();
        let (timing, client_gone, converter_error, transport_error) =
            run_transform(body, false).await;
        assert!(timing.first_byte.is_some(), "ttfb latched");
        assert!(
            timing.first_content.is_some(),
            "thinking delta latches first_content"
        );
        assert!(timing.gen_ms().is_some(), "gen span present at EOF");
        assert!(!timing.saw_error_event && !client_gone);
        assert!(converter_error.is_none() && !transport_error);
    }

    #[tokio::test]
    async fn transform_pump_reports_protocol_failure_not_client_disconnect() {
        // response.failed under a clean HTTP 200 → the converter preserves
        // the failure; the closure's provider-error signal comes from it.
        let body = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\nevent: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n\n".to_string();
        let (timing, client_gone, converter_error, _) = run_transform(body, false).await;
        assert!(!client_gone);
        assert!(
            converter_error.is_some(),
            "protocol failure preserved by the converter"
        );
        assert!(
            timing.first_content.is_none(),
            "no content delta before the failure"
        );
    }

    #[tokio::test]
    async fn transform_pump_client_disconnect_never_claims_gen_or_failure() {
        // The CLIENT walks away mid-stream — deterministically: the mpsc
        // channel holds 16 events, the stream carries 30+ output deltas, and
        // the receiver is dropped without reading, so the pump MUST block on
        // a full channel and then fail its send. No conditional asserts.
        let mut body = String::from(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
        );
        for i in 0..30 {
            body.push_str(&format!(
                "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"chunk {i}\"}}\n\n"
            ));
        }
        body.push_str(
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n",
        );
        let (timing, client_gone, converter_error, transport_error) =
            run_transform(body, true).await;
        assert!(client_gone, "dropped receiver must surface as client_gone");
        assert!(timing.client_gone);
        assert_eq!(
            timing.gen_ms(),
            None,
            "client truncation never becomes a measured span"
        );
        // The exact production decision: whatever the converter thinks of
        // the truncation WE caused, a client disconnect is never a provider
        // failure (RequestFinished.aborted = false).
        assert!(
            !provider_failure(
                client_gone,
                transport_error,
                converter_error.is_some(),
                timing.saw_error_event,
            ),
            "client disconnect must not count as a provider failure"
        );
    }
    #[tokio::test]
    async fn sse_passthrough_records_ttfb_and_first_output_delta() {
        // Perf telemetry v1 (trinity contract C1/C8, passthrough path): the
        // finished event carries TTFB (first body chunk) and TTFT (first
        // content_block_delta — thinking deltas count) as millis offsets.
        const SSE_BODY: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hm\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n";
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::OkSse { body: SSE_BODY });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        state.events = Some(tx);

        let response = forward(&state, client_request(r#"{"stream":true}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response_body(response).await;

        // Drain events until the finish (the closure fires after last chunk).
        let finished = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await.expect("events channel open") {
                    ActivityEvent::RequestFinished {
                        fast,
                        ttfb_ms,
                        ttft_ms,
                        tokens,
                        ..
                    } => break (fast, ttfb_ms, ttft_ms, tokens),
                    _ => continue,
                }
            }
        })
        .await
        .expect("finished event");
        let (fast, ttfb_ms, ttft_ms, tokens) = finished;
        assert_eq!(fast, Some(false), "claude passthrough: fast recorded off");
        assert!(ttfb_ms.is_some(), "TTFB captured on first body chunk");
        assert!(
            ttft_ms.is_some(),
            "TTFT captured on first content_block_delta (thinking counts)"
        );
        assert!(
            ttft_ms.unwrap() >= ttfb_ms.unwrap(),
            "first output delta cannot precede first byte"
        );
        assert_eq!(tokens.expect("usage").output, 42);
    }

    #[tokio::test]
    async fn sse_passthrough_without_content_delta_leaves_ttft_none() {
        // A stream that never emits a content delta (usage frames only) must
        // stay honest: ttfb recorded, ttft absent — the request stays in the
        // approximate (e2e-only) series, never fabricated into measured.
        const SSE_BODY: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n";
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::OkSse { body: SSE_BODY });
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = test_state(&upstream, vec![oauth_account("a", "at-a")]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        state.events = Some(tx);

        let response = forward(&state, client_request(r#"{"stream":true}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response_body(response).await;

        let (ttfb_ms, ttft_ms) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await.expect("events channel open") {
                    ActivityEvent::RequestFinished {
                        ttfb_ms, ttft_ms, ..
                    } => break (ttfb_ms, ttft_ms),
                    _ => continue,
                }
            }
        })
        .await
        .expect("finished event");
        assert!(ttfb_ms.is_some(), "TTFB still captured");
        assert_eq!(ttft_ms, None, "no content delta → no first-output claim");
    }

    #[tokio::test]
    async fn unreachable_upstream_is_transient_and_closes_connection() {
        // Port 9 (discard) on localhost: connection refused → transient.
        let state = test_state("http://127.0.0.1:9", vec![oauth_account("a", "at-a")]);
        let response = forward(&state, client_request("{}")).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.headers().get("connection").expect("connection"),
            "close",
            "transient errors close the client connection"
        );
        let body = String::from_utf8(response_body(response).await).expect("text");
        assert!(body.contains("Connection refused"), "the reason: {body}");
        let snapshot = state.pool.snapshot();
        assert!(
            snapshot.accounts[0].healthy,
            "transient errors do not mark the account"
        );
    }

    /// Everything the relay reads off a converter after feeding it `events`
    /// as SSE `data:` lines: emitted bytes, usage, event count, raw usage,
    /// error message and the aggregate.
    type ConverterReadout = (
        Vec<u8>,
        sse::StreamUsage,
        u64,
        Option<serde_json::Value>,
        Option<String>,
        Option<serde_json::Value>,
    );

    fn feed<T: sse::SseTransform>(converter: &mut T, events: &[serde_json::Value]) -> Vec<u8> {
        let mut out = Vec::new();
        for event in events {
            out.extend(converter.on_event(&format!("data: {event}")));
        }
        out.extend(converter.on_end());
        out
    }

    #[test]
    fn intermediate_messages_never_seed_a_missing_usage_counter() {
        use crate::tui::Endpoint;
        use serde_json::json;
        let state = test_state("http://127.0.0.1:9", vec![oauth_account("a", "at-a")]);
        for (model, group, endpoint) in [
            ("grok-4.7", BackendGroup::Grok, Endpoint::OpenAi),
            ("gpt-6.3-astra", BackendGroup::Codex, Endpoint::Google),
            ("argon", BackendGroup::Gemini, Endpoint::OpenAi),
        ] {
            let mut ctx = ctx_for_group(model, group);
            ctx.endpoint_origin = endpoint;
            let mut converter = translate_converter(&state, &ctx, group);
            let (events, expected) = if group == BackendGroup::Gemini {
                (
                    vec![
                        json!({"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}),
                    ],
                    json!({}),
                )
            } else {
                (
                    vec![
                        json!({"type":"response.created","response":{"id":"r"}}),
                        json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[],"usage":{"output_tokens":3}}}),
                    ],
                    json!({"output_tokens":3}),
                )
            };
            let wire = String::from_utf8(feed(&mut converter, &events)).unwrap();
            let frames: Vec<_> = wire.split("\n\n").filter_map(sse::event_json).collect();
            assert_eq!(frames[0]["message"]["usage"], json!({}), "{model}");
            let delta = frames
                .iter()
                .find(|v| v["type"] == "message_delta")
                .unwrap();
            assert_eq!(delta["usage"], expected, "{model}");
            assert_eq!(converter.into_message_json().unwrap()["usage"], expected);
        }
    }

    fn wrapped_readout(
        converter: TranslateConverter,
        events: &[serde_json::Value],
    ) -> ConverterReadout {
        let mut converter = converter.for_client(crate::tui::Endpoint::Anthropic, true);
        let bytes = feed(&mut converter, events);
        let usage = sse::SseTransform::usage(&converter);
        let events_seen = converter.events_seen();
        let raw_usage = converter.raw_usage().cloned();
        let error = converter.error_message().map(str::to_string);
        (
            bytes,
            usage,
            events_seen,
            raw_usage,
            error,
            converter.into_message_json(),
        )
    }

    /// `TranslateConverter` is pure delegation: the Responses arm (codex /
    /// grok / auto classifier) reports exactly what the bare converter does
    /// for the same events, safeguards flag included.
    #[test]
    fn translate_converter_responses_arm_matches_the_bare_converter() {
        let events = vec![
            serde_json::json!({"type": "response.created", "response": {"id": "r1"}}),
            serde_json::json!({"type": "response.output_item.added",
                               "item": {"type": "message", "role": "assistant"}}),
            serde_json::json!({"type": "response.output_text.delta", "delta": "hi"}),
            serde_json::json!({"type": "response.completed",
                               "response": {"id": "r1", "status": "completed",
                                            "usage": {"input_tokens": 12, "output_tokens": 3}}}),
        ];
        let mut bare = responses::ResponsesSseConverter::with_model("gpt-x".to_string())
            .with_safeguards_requested(true);
        let bytes = feed(&mut bare, &events);
        let expected: ConverterReadout = (
            bytes,
            sse::SseTransform::usage(&bare),
            bare.events_seen(),
            bare.raw_usage().cloned(),
            bare.error_message().map(str::to_string),
            bare.into_message_json(),
        );
        let wrapped = TranslateConverter::from(responses::ResponsesSseConverter::with_model(
            "gpt-x".to_string(),
        ));
        let actual = wrapped_readout(wrapped, &events);
        assert!(!actual.0.is_empty(), "the arm emitted Anthropic SSE");
        assert_eq!(actual.2, 4, "every upstream event counted");
        assert!(actual.5.is_some(), "aggregate produced");
        assert_eq!(actual, expected);
    }

    /// The Gemini arm reports exactly what the bare `GeminiSseConverter`
    /// does — for a clean text turn and for a mid-stream upstream error. The
    /// relay reaches this arm only once the gemini dispatch is wired.
    #[test]
    fn translate_converter_gemini_arm_matches_the_bare_converter() {
        let text = serde_json::json!({"response": {
            "candidates": [{"content": {"role": "model", "parts": [{"text": "hi"}]},
                            "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2,
                              "thoughtsTokenCount": 1, "totalTokenCount": 13},
            "responseId": "resp-1",
        }});
        let error = serde_json::json!({"error": {"code": 404, "status": "NOT_FOUND",
                                                 "message": "model not found"}});
        for (label, events) in [("text", vec![text]), ("error", vec![error])] {
            let mut bare =
                gemini::GeminiSseConverter::with_model("gemini-4-argon-high".to_string())
                    .with_safeguards_requested(true);
            let bytes = feed(&mut bare, &events);
            let expected: ConverterReadout = (
                bytes,
                sse::SseTransform::usage(&bare),
                bare.events_seen(),
                bare.raw_usage().cloned(),
                bare.error_message().map(str::to_string),
                bare.into_message_json(),
            );
            let wrapped = TranslateConverter::from(gemini::GeminiSseConverter::with_model(
                "gemini-4-argon-high".to_string(),
            ));
            let actual = wrapped_readout(wrapped, &events);
            assert!(
                !actual.0.is_empty(),
                "{label}: the arm emitted Anthropic SSE"
            );
            assert_eq!(actual.2, 1, "{label}: the upstream event counted");
            assert_eq!(actual, expected, "{label}");
        }
        // The error stream surfaces through the wrapper's accessor (the relay
        // reads it for provider-health accounting).
        let wrapped = TranslateConverter::from(gemini::GeminiSseConverter::with_model(
            "gemini-4-argon-high".to_string(),
        ));
        let (.., error, _) = wrapped_readout(
            wrapped,
            &[serde_json::json!({"error": {"status": "NOT_FOUND", "message": "gone"}})],
        );
        assert!(error.is_some_and(|message| message.contains("NOT_FOUND")));
    }

    // ---- gemini OAuth client not configured (llmux ships none) ----

    const GEMINI_NO_CLIENT: &str = "gemini OAuth client not configured: set gemini.client_id and \
        gemini.client_secret in llmux.json (or LLMUX_GEMINI_CLIENT_ID / \
        LLMUX_GEMINI_CLIENT_SECRET) — the daemon reads them at startup, so restart llmux after \
        setting them";

    /// A gemini-only state on the in-process mock, the token endpoint on the
    /// mock too (so a grant that leaked would be SEEN), and NO OAuth client
    /// — set on the state directly, never read from the developer's
    /// environment.
    fn unconfigured_gemini_state(upstream: &str, expires_at_ms: u64) -> AppState {
        let mut config = Config {
            upstream: upstream.to_string(),
            accounts: vec![AccountConfig {
                name: "gemini:g@example.com".into(),
                credential: AccountCredential::Gemini {
                    email: "g@example.com".into(),
                    access_token: "at-g".into(),
                    refresh_token: "rt-g".into(),
                    expires_at_ms,
                    project_id: "proj-1".into(),
                    last_refresh_ms: None,
                },
            }],
            ..Default::default()
        };
        // Set BEFORE `AppState::new`: the gemini provider captures its
        // upstream at construction, and nothing may reach Google.
        config.gemini.upstream = upstream.to_string();
        config.gemini.token_url = format!("{upstream}/gemini-token");
        config.proxy.idle_probe.enabled = false;
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = None;
        state.activity_log_path = None;
        state.raw_io_path = None;
        state.gemini_oauth = None;
        state
            .pool
            .evaluate(None, &state.select_params(), SystemTime::now());
        state
    }

    fn gemini_request() -> axum::extract::Request {
        client_request(
            r#"{"model":"gemini","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
        )
    }

    /// Refreshing without the OAuth client is a configuration failure: no
    /// token grant leaves the process, the message names the fix, and the
    /// account keeps its health and its credential — never "refresh token
    /// dead, re-login required".
    #[tokio::test]
    async fn gemini_refresh_without_an_oauth_client_is_a_config_failure_not_a_dead_token() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let state = unconfigured_gemini_state(&upstream, 1);
        let id = AccountId("gemini:g@example.com".into());
        let (credential, fingerprint) = state
            .pool
            .credential_with_fingerprint(&id)
            .expect("account");

        let outcome =
            refresh_credential(&state, &id, &credential, &fingerprint, "test_refresh").await;

        match outcome {
            RefreshOutcome::Misconfigured { message } => assert_eq!(message, GEMINI_NO_CLIENT),
            _ => panic!("expected a configuration failure"),
        }
        assert!(
            shared.seen.lock().expect("lock").is_empty(),
            "no token grant sent"
        );
        let account = &state.pool.snapshot().accounts[0];
        assert!(account.healthy, "never benched");
        assert_eq!(account.auth_failure_status, None);
        assert_eq!(
            state.pool.credential(&id),
            Some(credential),
            "credential untouched"
        );
    }

    /// A request can hold a credential for minutes and meet its 401 after
    /// another one has refreshed it. The refresh token it holds is spent, so
    /// it must take the pool's new credential and send nothing.
    #[tokio::test]
    async fn a_retired_credential_is_never_sent_to_the_token_endpoint_again() {
        let (token_endpoint, grants) = token_endpoint(StatusCode::OK, NEW_TOKENS).await;
        let grok = AccountConfig {
            name: "g".into(),
            credential: AccountCredential::Grok {
                subject: "sub".into(),
                access_token: "at-old".into(),
                refresh_token: "rt-old".into(),
                expires_at_ms: 1,
                token_endpoint,
                last_refresh_ms: None,
            },
        };
        let state = test_state("http://127.0.0.1:9", vec![grok]);
        let id = AccountId("g".into());
        let (held, fingerprint) = state.pool.credential_with_fingerprint(&id).unwrap();

        let first = refresh_credential(&state, &id, &held, &fingerprint, "test").await;
        assert!(matches!(first, RefreshOutcome::Refreshed(_)));
        let late = refresh_credential(&state, &id, &held, &fingerprint, "test").await;
        assert!(matches!(late, RefreshOutcome::Superseded));
        assert_eq!(grants.load(SeqCst), 1);
    }

    /// A token endpoint that counts its grants and answers each after 200 ms.
    async fn token_endpoint(status: StatusCode, body: &'static str) -> (String, Arc<AtomicUsize>) {
        let grants = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&grants);
        let answer = move || {
            counted.fetch_add(1, SeqCst);
            async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                (status, body)
            }
        };
        let app = Router::new().route("/token", post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, grants)
    }

    const NEW_TOKENS: &str =
        r#"{"access_token":"at-new","refresh_token":"rt-new","expires_in":3600}"#;

    /// `refresh_credential` with what the pool holds now, as its own task.
    fn refreshing(state: &AppState, id: &AccountId) -> tokio::task::JoinHandle<RefreshOutcome> {
        let (state, id) = (state.clone(), id.clone());
        let (held, fingerprint) = state.pool.credential_with_fingerprint(&id).unwrap();
        tokio::spawn(
            async move { refresh_credential(&state, &id, &held, &fingerprint, "test").await },
        )
    }

    async fn until(done: impl Fn() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out");
    }

    /// The refresh failed, and then the owner signed in again. The failure is
    /// the old login's: a request that still holds that one takes the new.
    /// Until then the failure is shared, without another grant.
    #[tokio::test]
    async fn a_failed_refresh_says_nothing_about_a_later_login() {
        for (status, body) in [
            (StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#),
            (StatusCode::TOO_MANY_REQUESTS, "{}"),
        ] {
            let (url, grants) = token_endpoint(status, body).await;
            let mut state = test_state("http://127.0.0.1:9", vec![oauth_account("a", "at-a")]);
            state.refresher =
                Arc::new(crate::proxy::refresh::RefreshCoalescer::with_token_url(url));
            let id = AccountId("a".into());
            let (held, fingerprint) = state.pool.credential_with_fingerprint(&id).unwrap();

            for _ in 0..2 {
                let failed = refresh_credential(&state, &id, &held, &fingerprint, "test").await;
                match failed {
                    RefreshOutcome::Permanent { status: got, .. } => {
                        assert_eq!((status, got), (StatusCode::BAD_REQUEST, status));
                    }
                    RefreshOutcome::Failed { status: got } => {
                        assert_eq!((status, got), (StatusCode::TOO_MANY_REQUESTS, Some(status)));
                    }
                    _ => panic!("{status}: not a failure"),
                }
            }
            assert_eq!(grants.load(SeqCst), 1, "{status}: one grant for both");
            let mut relogin = oauth_account("a", "at-relogin");
            if let AccountCredential::Oauth { refresh_token, .. } = &mut relogin.credential {
                *refresh_token = "rt-relogin".into();
            }
            state.pool.reload_accounts(&[relogin]);
            let late = refresh_credential(&state, &id, &held, &fingerprint, "test").await;
            assert!(matches!(late, RefreshOutcome::Superseded), "{status}");
            // The new login itself is tried, whatever happened to the old one.
            let _ = refreshing(&state, &id).await.unwrap();
            assert_eq!(grants.load(SeqCst), 2, "{status}");
        }
    }

    fn gemini(project: &str) -> AccountConfig {
        AccountConfig {
            name: "a".into(),
            credential: AccountCredential::Gemini {
                email: "a@example.com".into(),
                access_token: "at-a".into(),
                refresh_token: "rt-a".into(),
                expires_at_ms: 1,
                project_id: project.into(),
                last_refresh_ms: None,
            },
        }
    }

    /// A daemon with `account` in the pool and in its config file, whose
    /// refreshes go to `token_url`. The directory is the caller's to remove.
    fn state_with_config_file(
        account: AccountConfig,
        token_url: &str,
    ) -> (AppState, std::path::PathBuf, std::path::PathBuf) {
        let mut state = test_state("http://127.0.0.1:9", vec![account]);
        state.refresher = Arc::new(crate::proxy::refresh::RefreshCoalescer::with_token_url(
            token_url,
        ));
        state.config.gemini.token_url = token_url.into();
        state.gemini_oauth = Some(crate::auth::gemini::GeminiOAuthClient {
            id: "id".into(),
            secret: "secret".into(),
        });
        let (dir, config_path) = seeded_config(&state);
        state.config_path = Some(config_path.clone());
        (state, dir, config_path)
    }

    /// Google sends no new refresh token: the account keeps the one it has,
    /// and spends it again as soon as the next refresh is due.
    #[tokio::test]
    async fn a_refresh_token_that_does_not_rotate_is_kept_and_used_again() {
        const ACCESS_TOKEN_ONLY: &str = r#"{"access_token":"at-new","expires_in":60}"#;
        let (url, grants) = token_endpoint(StatusCode::OK, ACCESS_TOKEN_ONLY).await;
        let (state, dir, config_path) = state_with_config_file(gemini("proj-1"), &url);
        let id = AccountId("a".into());
        for grant in 1..=2 {
            let outcome = refreshing(&state, &id).await.unwrap();
            assert!(matches!(outcome, RefreshOutcome::Refreshed(_)));
            assert_eq!(grants.load(SeqCst), grant);
            let in_pool = state.pool.credential(&id).expect("account");
            let json = serde_json::to_value(&in_pool).unwrap();
            assert_eq!(json["access_token"], "at-new");
            assert_eq!(json["refresh_token"], "rt-a");
            let on_disk = crate::config::load_path(&config_path).expect("config");
            assert_eq!(on_disk.accounts[0].credential, in_pool);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The account changes while its refresh runs, and keeps its refresh
    /// token: the file was reloaded with a newer access token, or its Cloud
    /// Code project was found. The token is spent once, and the new ones go to
    /// the account as it is now. Dropping them would lose the login.
    #[tokio::test]
    async fn an_account_that_changes_during_its_refresh_gets_the_new_tokens() {
        let (url, grants) = token_endpoint(StatusCode::OK, NEW_TOKENS).await;
        for (before, after) in [
            (
                oauth_account("a", "at-a"),
                oauth_account("a", "at-reloaded"),
            ),
            (gemini(""), gemini("proj-1")),
        ] {
            grants.store(0, SeqCst);
            let (state, dir, config_path) = state_with_config_file(before, &url);
            let id = AccountId("a".into());

            let first = refreshing(&state, &id);
            until(|| grants.load(SeqCst) == 1).await;
            crate::config::update_path(&config_path, |c| c.accounts = vec![after.clone()])
                .expect("reload");
            state.pool.reload_accounts(std::slice::from_ref(&after));
            let second = refreshing(&state, &id);
            for outcome in [first.await.unwrap(), second.await.unwrap()] {
                assert!(matches!(outcome, RefreshOutcome::Refreshed(_)));
            }

            assert_eq!(grants.load(SeqCst), 1, "the refresh token is spent once");
            let on_disk = crate::config::load_path(&config_path).expect("config");
            let in_pool = state.pool.credential(&id).expect("account");
            assert_eq!(on_disk.accounts[0].credential, in_pool);
            let json = serde_json::to_value(&in_pool).unwrap();
            assert_eq!(json["access_token"], "at-new");
            assert_eq!(json["refresh_token"], "rt-new");
            assert_eq!(
                json.get("project_id").and_then(|p| p.as_str()),
                (json["type"] == "gemini").then_some("proj-1")
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A refresh got its tokens while somebody else holds the config lock, and
    /// that one changes the account in the file and in the pool. Every such
    /// change in the daemon has this shape. Runs `change` in that moment and
    /// returns what the pool and the file hold once everything is done.
    async fn change_under_the_lock_during_a_refresh(
        change: fn(&AppState, &std::path::Path),
    ) -> (Vec<RefreshOutcome>, AccountCredential, AccountCredential) {
        let (url, grants) = token_endpoint(StatusCode::OK, NEW_TOKENS).await;
        let mut state = test_state("http://127.0.0.1:9", vec![oauth_account("a", "at-a")]);
        state.refresher = Arc::new(crate::proxy::refresh::RefreshCoalescer::with_token_url(url));
        let (dir, config_path) = seeded_config(&state);
        state.config_path = Some(config_path.clone());
        let id = AccountId("a".into());

        let (locked, is_locked) = std::sync::mpsc::channel::<()>();
        let writer = {
            let (state, path) = (state.clone(), config_path.clone());
            std::thread::spawn(move || {
                let _held = crate::config::write_lock();
                locked.send(()).unwrap();
                while grants.load(SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                // The answer takes 200 ms; then the refresh waits for the lock.
                std::thread::sleep(Duration::from_millis(600));
                change(&state, &path);
            })
        };
        is_locked.recv().unwrap();
        let waiting = [refreshing(&state, &id), refreshing(&state, &id)];
        let mut outcomes = Vec::new();
        for outcome in waiting {
            outcomes.push(outcome.await.unwrap());
        }
        writer.join().unwrap();
        let on_disk = crate::config::load_path(&config_path).expect("config");
        let _ = std::fs::remove_dir_all(&dir);
        let in_pool = state.pool.credential(&id).expect("account");
        (outcomes, in_pool, on_disk.accounts[0].credential.clone())
    }

    /// A reload reads the file and applies it to the pool. It must not bring
    /// back the token that the refresh has just spent.
    #[tokio::test]
    async fn a_reload_during_a_refresh_does_not_restore_the_spent_token() {
        let (outcomes, in_pool, on_disk) = change_under_the_lock_during_a_refresh(|state, path| {
            let config = crate::config::load_path(path).expect("reload");
            state.pool.reload_accounts(&config.accounts);
        })
        .await;
        assert_eq!(in_pool.refresh_token(), Some("rt-new"));
        assert_eq!(on_disk, in_pool);
        for outcome in outcomes {
            assert!(matches!(outcome, RefreshOutcome::Refreshed(fresh) if fresh == in_pool));
        }
    }

    /// The owner signs in again. Everybody who waits for the refresh gets the
    /// new login, and its tokens are written nowhere.
    #[tokio::test]
    async fn a_login_during_a_refresh_supersedes_it_for_everybody() {
        let (outcomes, in_pool, on_disk) = change_under_the_lock_during_a_refresh(|state, path| {
            let mut relogin = oauth_account("a", "at-relogin");
            if let AccountCredential::Oauth { refresh_token, .. } = &mut relogin.credential {
                *refresh_token = "rt-relogin".into();
            }
            let relogin = std::slice::from_ref(&relogin);
            crate::config::update_path(path, |c| c.accounts = relogin.to_vec()).expect("write");
            state.pool.reload_accounts(relogin);
        })
        .await;
        assert_eq!(in_pool.refresh_token(), Some("rt-relogin"));
        assert_eq!(on_disk, in_pool);
        for outcome in outcomes {
            assert!(matches!(outcome, RefreshOutcome::Superseded));
        }
    }

    /// A failure is the failure of what was tried. The operator corrects the
    /// token endpoint of a Grok account and keeps the login: the next refresh
    /// goes to the new address, although the old one failed a second ago.
    #[tokio::test]
    async fn a_corrected_token_endpoint_is_tried_at_once() {
        let (wrong, _) =
            token_endpoint(StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#).await;
        let (right, grants) = token_endpoint(StatusCode::OK, NEW_TOKENS).await;
        let grok = |token_endpoint: &str| AccountConfig {
            name: "g".into(),
            credential: AccountCredential::Grok {
                subject: "sub".into(),
                access_token: "at-old".into(),
                refresh_token: "rt-old".into(),
                expires_at_ms: 1,
                token_endpoint: token_endpoint.into(),
                last_refresh_ms: None,
            },
        };
        let state = test_state("http://127.0.0.1:9", vec![grok(&wrong)]);
        let id = AccountId("g".into());
        let failed = refreshing(&state, &id).await.unwrap();
        assert!(matches!(failed, RefreshOutcome::Permanent { .. }));
        state.pool.reload_accounts(&[grok(&right)]);
        let fresh = refreshing(&state, &id).await.unwrap();
        assert!(matches!(fresh, RefreshOutcome::Refreshed(_)));
        assert_eq!(grants.load(SeqCst), 1);
    }

    /// An already-expired gemini token with no OAuth client: answered with
    /// the fix BEFORE any upstream call, the account left healthy.
    #[tokio::test]
    async fn gemini_expired_token_without_an_oauth_client_answers_the_fix_without_upstream() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let state = unconfigured_gemini_state(&upstream, 1);

        let response = forward(&state, gemini_request()).await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body: serde_json::Value =
            serde_json::from_slice(&response_body(response).await).expect("json");
        assert_eq!(body["error"]["message"], GEMINI_NO_CLIENT);
        assert!(
            shared.seen.lock().expect("lock").is_empty(),
            "no upstream call"
        );
        assert!(state.pool.snapshot().accounts[0].healthy, "never benched");
    }

    /// A gemini 401 asks for ONE forced refresh; without the OAuth client
    /// none can be sent. The client gets the fix, and the 401 does not
    /// bench the account (the missing client is not the account's fault).
    #[tokio::test]
    async fn gemini_401_without_an_oauth_client_answers_the_fix_and_never_benches() {
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::RequireBearer {
                accept: &[],
                body: "{}",
            });
        let upstream = spawn_mock(shared.clone()).await;
        let state = unconfigured_gemini_state(&upstream, far_future_ms());

        let response = forward(&state, gemini_request()).await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body: serde_json::Value =
            serde_json::from_slice(&response_body(response).await).expect("json");
        assert_eq!(body["error"]["message"], GEMINI_NO_CLIENT);
        let seen = shared.seen.lock().expect("lock").clone();
        assert_eq!(seen.len(), 1, "the stream call only, no token grant");
        assert_ne!(seen[0].path, "/gemini-token");
        let account = &state.pool.snapshot().accounts[0];
        assert!(account.healthy, "a missing client never benches");
        assert_eq!(account.auth_failure_status, None);
    }

    // ---- .prd/28 account lending: a request walks its key's pools (T1) ----

    /// The single-lane lease the pre-walk tests above exercise: the `shared`
    /// lane of `group`, exactly the old per-group entry point.
    fn acquire_lease(
        state: &AppState,
        group: Option<BackendGroup>,
        params: &select::SelectParams,
        scope: select::RequestScope,
    ) -> Result<crate::scheduler::AccountLease, ExhaustInfo> {
        acquire_lease_in(
            state,
            &Lane::shared(group),
            params,
            scope,
            &HashSet::new(),
            &[],
        )
    }

    /// A live client key `id`, so its dedicated `key:<id>` pool exists.
    fn live_key(id: &str) -> crate::config::ClientKey {
        crate::config::ClientKey {
            id: id.to_string(),
            name: format!("name-{id}"),
            email: None,
            kind: crate::config::ClientKeyKind::Default,
            key_prefix: "lmk-test".into(),
            key_digest: format!("sha256:{id}"),
            account_manager_grant: None,
            retired_digests: Vec::new(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
        }
    }

    fn assign(config: &mut Config, account: &str, pool: &str) {
        config.account_pools.insert(
            account.to_string(),
            crate::config::AccountPool {
                pool: pool.to_string(),
                until: None,
                until_source: None,
            },
        );
    }

    /// State for the pool-walk tests. Unlike [`test_state`] no lane is
    /// seeded: every lane selects on its first request, from its own members.
    fn pool_state(
        upstream: &str,
        accounts: Vec<AccountConfig>,
        configure: impl FnOnce(&mut Config),
    ) -> AppState {
        let mut config = Config {
            upstream: upstream.to_string(),
            accounts,
            ..Default::default()
        };
        config.proxy.idle_probe.enabled = false;
        configure(&mut config);
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = None;
        state.activity_log_path = None;
        state.raw_io_path = None;
        state
    }

    /// `request` as the auth gate hands it on for tenant `id`.
    fn as_tenant(mut request: axum::extract::Request, id: &str) -> axum::extract::Request {
        request.extensions_mut().insert(crate::proxy::keys::Tenant {
            id: id.to_string(),
            name: id.to_string(),
            admin: false,
            retired_secret: false,
        });
        request
    }

    /// A fresh 7d reading for `account`, resetting in a day.
    fn record_7d(state: &AppState, account: &str, utilization: f64) {
        let now = SystemTime::now();
        let reading = rl_headers::ParsedRateLimitHeaders {
            seven_day: Some(rl_headers::WindowReading {
                utilization,
                resets_at: now + Duration::from_secs(86_400),
            }),
            ..Default::default()
        };
        state
            .pool
            .record_headers(&AccountId(account.into()), &reading, now);
    }

    /// The bearer of every upstream call so far, in order.
    fn bearers(shared: &MockShared) -> Vec<String> {
        shared
            .seen
            .lock()
            .expect("seen lock")
            .iter()
            .filter_map(|s| s.authorization.clone())
            .collect()
    }

    const OPUS: &str = r#"{"model":"claude-opus-4-8","max_tokens":1}"#;

    /// Scenario 2: K's dedicated subscription serves K even while a shared
    /// one scores higher; another key J is never served by it, not even
    /// when `shared` is exhausted.
    #[tokio::test]
    async fn scenario_2_a_key_is_served_by_its_dedicated_subscription() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                c.client_keys.push(live_key("k-2"));
                assign(c, "lent", "key:k-1");
            },
        );
        record_7d(&state, "lent", 0.6);
        record_7d(&state, "s", 0.05);

        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        let j = forward(&state, as_tenant(client_request(OPUS), "k-2")).await;
        assert_eq!(j.status(), StatusCode::OK);
        assert_eq!(bearers(&shared), ["Bearer at-lent", "Bearer at-s"]);

        state.pool.record_429(
            &AccountId("s".into()),
            Some(Duration::from_secs(1800)),
            SystemTime::now(),
        );
        let j = forward(&state, as_tenant(client_request(OPUS), "k-2")).await;
        assert_eq!(j.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            bearers(&shared).len(),
            2,
            "J never reaches K's subscription"
        );
    }

    /// Scenario 3 (ceiling from headers): L, K's sticky current, crosses its
    /// 7d ceiling on a response. K's next request is served from `shared`
    /// with no 429; once L recovers, K is served by L again.
    #[tokio::test]
    async fn scenario_3_a_lent_subscription_at_its_ceiling_falls_back_to_shared() {
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::OkUtil {
                body: r#"{"ok":1}"#,
                utilization: "1.0",
            });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
            },
        );
        for _ in 0..2 {
            let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
            assert_eq!(k.status(), StatusCode::OK);
        }
        assert_eq!(bearers(&shared), ["Bearer at-lent", "Bearer at-s"]);

        record_7d(&state, "lent", 0.1);
        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        assert_eq!(bearers(&shared)[2], "Bearer at-lent", "L serves K again");
    }

    /// Scenario 3 (retry-after over 5 s): the same request moves on to
    /// `shared` with no 429, and a recovered L serves K again.
    #[tokio::test]
    async fn scenario_3_a_long_retry_after_on_the_lent_subscription_moves_to_shared() {
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::Rate {
                retry_after: Some(6),
            });
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
            },
        );
        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        assert_eq!(bearers(&shared), ["Bearer at-lent", "Bearer at-s"]);

        let lent = AccountId("lent".into());
        let fingerprint = state.pool.fingerprint(&lent).expect("lent");
        assert!(state
            .pool
            .clear_cooldown_if(&lent, &fingerprint, SystemTime::now()));
        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        assert_eq!(bearers(&shared)[2], "Bearer at-lent", "L serves K again");
    }

    /// Scenario 3b: a 429 without `retry-after` on L sends K to `shared` at
    /// once — no 502, and no 8 s pacing on L.
    #[tokio::test]
    async fn scenario_3b_a_headerless_429_on_the_lent_subscription_moves_to_shared_at_once() {
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::Rate { retry_after: None });
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
            },
        );
        let started = std::time::Instant::now();
        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "no pacing on L, took {:?}",
            started.elapsed()
        );
        assert_eq!(bearers(&shared), ["Bearer at-lent", "Bearer at-s"]);
    }

    fn codex_account(name: &str, token: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Codex {
                account_id: format!("acct-{name}"),
                access_token: token.to_string(),
                refresh_token: format!("crt-{name}"),
                expires_at_ms: far_future_ms(),
                last_refresh_ms: None,
            },
        }
    }

    /// The account of the first `RequestRouted` event received so far.
    fn routed_account(rx: &mut tokio::sync::mpsc::Receiver<ActivityEvent>) -> Option<String> {
        while let Ok(event) = rx.try_recv() {
            if let ActivityEvent::RequestRouted { account, .. } = event {
                return Some(account);
            }
        }
        None
    }

    const CODEX: &str = r#"{"model":"gpt-5.5","max_tokens":1}"#;

    /// Scenario 4: K's Codex request with no Codex member in `key:K` is
    /// served from `shared`; with no Codex member anywhere in K's walk, the
    /// no-account outcome applies (404, or the group fallback), never 429.
    #[tokio::test]
    async fn scenario_4_a_group_missing_from_the_key_pool_is_served_by_shared() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let accounts = || {
            vec![
                oauth_account("lent", "at-lent"),
                codex_account("cx", "at-cx"),
            ]
        };
        let mut state = pool_state(&upstream, accounts(), |c| {
            c.codex.upstream = upstream.clone();
            c.client_keys.push(live_key("k-1"));
            assign(c, "lent", "key:k-1");
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        state.events = Some(tx);
        let k = forward(&state, as_tenant(client_request(CODEX), "k-1")).await;
        assert_ne!(k.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(routed_account(&mut rx).as_deref(), Some("cx"));

        // The only Codex subscription is lent to another key J.
        for on_empty_group in ["error", "fallback"] {
            let shared = MockShared::default();
            let upstream = spawn_mock(shared.clone()).await;
            let mut state = pool_state(&upstream, accounts(), |c| {
                c.codex.upstream = upstream.clone();
                c.routing.on_empty_group = on_empty_group.to_string();
                c.client_keys.push(live_key("k-1"));
                c.client_keys.push(live_key("k-2"));
                assign(c, "lent", "key:k-1");
                assign(c, "cx", "key:k-2");
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel(256);
            state.events = Some(tx);
            let k = forward(&state, as_tenant(client_request(CODEX), "k-1")).await;
            if on_empty_group == "error" {
                assert_eq!(k.status(), StatusCode::NOT_FOUND);
                assert_eq!(routed_account(&mut rx), None);
            } else {
                assert_ne!(k.status(), StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(routed_account(&mut rx).as_deref(), Some("lent"));
            }
            assert!(
                !bearers(&shared).iter().any(|b| b.contains("at-cx")),
                "J's Codex subscription never serves K ({on_empty_group})"
            );
        }
    }

    /// Scenario 7: with `default_pools = [lent]`, a key with no entry, the
    /// `legacy` tenant and keyless loopback (`local`) are served by `lent`
    /// first, while a `shared` subscription scores higher.
    #[tokio::test]
    async fn scenario_7_default_pools_lead_for_keys_without_an_entry_and_builtin_tenants() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("t", "at-t"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-9"));
                c.pools
                    .insert("lent".into(), crate::config::PoolConfig::default());
                c.default_pools = vec!["lent".into()];
                assign(c, "t", "lent");
            },
        );
        record_7d(&state, "t", 0.6);
        record_7d(&state, "s", 0.05);
        for request in [
            as_tenant(client_request(OPUS), "k-9"),
            as_tenant(client_request(OPUS), "legacy"),
            client_request(OPUS),
        ] {
            let response = forward(&state, request).await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert_eq!(bearers(&shared), ["Bearer at-t"; 3]);
    }

    /// Scenario 1, then the operator write (W19): a subscription added to the
    /// running daemon has no `account_pools` entry and is in `shared`, so a
    /// key with no assignments is served from it. Assigning it to another
    /// key's pool through the admin write takes effect on the very next
    /// request, with no restart: the first key moves to the remaining
    /// `shared` subscription, the second is served by the assigned one.
    #[tokio::test]
    async fn scenario_1_then_an_assignment_serves_the_key_on_its_next_request() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = pool_state(&upstream, vec![oauth_account("s", "at-s")], |c| {
            c.client_keys.push(live_key("k-1"));
            c.client_keys.push(live_key("k-2"));
        });
        let dir = std::env::temp_dir().join(format!(
            "llmux-pool-assign-fwd-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let path = dir.join("llmux.json");
        crate::config::save_path(&path, &state.config).expect("seed");
        state.config_path = Some(path.clone());
        state
            .inject_account(oauth_account("new", "at-new"))
            .expect("add account");
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(on_disk.accounts.iter().any(|a| a.name == "new"));
        assert!(
            on_disk.account_pools.is_empty(),
            "no entry for a new account"
        );
        record_7d(&state, "new", 0.05);
        record_7d(&state, "s", 0.6);
        assert!(state
            .pool
            .snapshot()
            .accounts
            .iter()
            .all(|a| a.pool.is_shared()));

        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        assert_eq!(bearers(&shared), ["Bearer at-new"], "scenario 1");

        let assigned = state.assign_pool("new", "key:k-2", None).expect("assign");
        assert_eq!(assigned.entry.pool, "key:k-2");
        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        let j = forward(&state, as_tenant(client_request(OPUS), "k-2")).await;
        assert_eq!(j.status(), StatusCode::OK);
        assert_eq!(
            bearers(&shared),
            ["Bearer at-new", "Bearer at-s", "Bearer at-new"]
        );
        let on_disk = crate::config::load_path(&path).expect("load");
        assert_eq!(on_disk.account_pools["new"].pool, "key:k-2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pass 2: when no lane serves normally, the first lane with a
    /// heuristic-degraded candidate serves through the degraded path rather
    /// than the request ending in a 429.
    #[tokio::test]
    async fn walk_pass_two_serves_a_heuristic_degraded_lane() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
            },
        );
        let now = SystemTime::now();
        state.pool.record_429(&AccountId("lent".into()), None, now);
        state
            .pool
            .record_429(&AccountId("s".into()), Some(Duration::from_secs(1800)), now);
        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        assert_eq!(bearers(&shared), ["Bearer at-lent"]);
    }

    /// The 2026-07-13 sweep across lanes: with every lane already
    /// heuristic-parked (a sibling's burst), a non-Fable request probes each
    /// lane's candidates once and then paces, as one lane holding the same
    /// accounts does — it never re-hammers the first degraded lane.
    #[tokio::test]
    async fn a_burst_across_lanes_sweeps_every_lane_then_paces() {
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::Rate { retry_after: None });
            script.push_back(Scripted::Rate { retry_after: None });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
            },
        );
        let now = SystemTime::now();
        state.pool.record_429(&AccountId("lent".into()), None, now);
        state.pool.record_429(&AccountId("s".into()), None, now);

        let started = std::time::Instant::now();
        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK, "paced, then served");
        assert!(
            started.elapsed() >= Duration::from_millis(7_500),
            "paced on the heuristic cooldown, took {:?}",
            started.elapsed()
        );
        let seen = bearers(&shared);
        assert_eq!(
            seen.len(),
            3,
            "both lanes probed once, then one reprobe: {seen:?}"
        );
        assert_eq!(&seen[..2], ["Bearer at-lent", "Bearer at-s"]);
    }

    /// R3 on a dedicated lane: a 429 with `retry-after` of 5 s or less waits
    /// on the same subscription.
    #[tokio::test]
    async fn a_short_retry_after_on_the_lent_subscription_stays_on_it() {
        let shared = MockShared::default();
        shared
            .script
            .lock()
            .expect("lock")
            .push_back(Scripted::Rate {
                retry_after: Some(0),
            });
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
            },
        );
        let k = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(k.status(), StatusCode::OK);
        assert_eq!(bearers(&shared), ["Bearer at-lent", "Bearer at-lent"]);
    }

    /// #71 / #83 for a keyed tenant whose dedicated pool is empty: the walk's
    /// memberless `key:K` lane changes neither answer.
    #[tokio::test]
    async fn an_empty_dedicated_pool_keeps_the_issue_71_answers() {
        let shared = MockShared::default();
        {
            let mut script = shared.script.lock().expect("lock");
            script.push_back(Scripted::Rate { retry_after: None });
            script.push_back(Scripted::Rate { retry_after: None });
        }
        let upstream = spawn_mock(shared.clone()).await;
        let state = test_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        );
        let fable = r#"{"model":"claude-fable-5","max_tokens":1}"#;
        let response = forward(&state, as_tenant(client_request(fable), "k-1")).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.headers().get("retry-after").is_none());

        let state = test_state("http://127.0.0.1:9", vec![oauth_account("a", "at-a")]);
        state.pool.record_429(
            &AccountId("a".into()),
            Some(Duration::from_secs(1800)),
            SystemTime::now(),
        );
        let response = forward(&state, as_tenant(client_request("{}"), "k-1")).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after: u64 = response
            .headers()
            .get("retry-after")
            .expect("retry-after")
            .to_str()
            .expect("ascii")
            .parse()
            .expect("seconds");
        assert!((1790..=1800).contains(&retry_after), "got {retry_after}");
    }

    /// The served lane's pool rides the routed and finished activity events
    /// and the raw-io record (trace T1 §4, §7). A walk-exhausted finish names
    /// neither an account nor a pool.
    #[tokio::test]
    async fn the_served_pool_rides_the_activity_events_and_raw_io() {
        let shared = MockShared::default();
        let upstream = spawn_mock(shared.clone()).await;
        let mut state = pool_state(
            &upstream,
            vec![oauth_account("lent", "at-lent"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
            },
        );
        let dir = std::env::temp_dir().join(format!(
            "llmux-rawio-pool-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let raw_path = dir.join("raw-io.jsonl");
        state.raw_io_path = Some(raw_path.clone());
        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        state.events = Some(tx);

        for request in [as_tenant(client_request(OPUS), "k-1"), client_request(OPUS)] {
            let response = forward(&state, request).await;
            assert_eq!(response.status(), StatusCode::OK);
            let _ = response_body(response).await;
        }
        let now = SystemTime::now();
        for account in ["lent", "s"] {
            state.pool.record_429(
                &AccountId(account.into()),
                Some(Duration::from_secs(1800)),
                now,
            );
        }
        let response = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

        let mut routed = Vec::new();
        let mut finished = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                ActivityEvent::RequestRouted { account, pool, .. } => {
                    routed.push((account, pool));
                }
                ActivityEvent::RequestFinished { account, pool, .. } => {
                    finished.push((account, pool));
                }
                _ => {}
            }
        }
        let served = |account: &str, pool: &str| (account.to_string(), Some(pool.to_string()));
        assert_eq!(routed, [served("lent", "key:k-1"), served("s", "shared")]);
        let served =
            |account: &str, pool: &str| (Some(account.to_string()), Some(pool.to_string()));
        assert_eq!(
            finished,
            [
                served("lent", "key:k-1"),
                served("s", "shared"),
                (None, None)
            ]
        );

        let records = crate::proxy::raw_io::load_all(&raw_path);
        let pools: Vec<(Option<&str>, Option<&str>)> = records
            .iter()
            .map(|r| (r.account.as_deref(), r.pool.as_deref()))
            .filter(|(account, _)| account.is_some())
            .collect();
        assert_eq!(
            pools,
            [(Some("lent"), Some("key:k-1")), (Some("s"), Some("shared"))]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A key that does not fit into a header: the request is refused before it
    /// leaves, and its row in the activity list ends, whatever the client speaks.
    #[tokio::test]
    async fn a_request_that_cannot_be_signed_ends_its_activity_row() {
        let api_key = "sk\nbroken".to_string();
        let claude = AccountCredential::Apikey {
            api_key: api_key.clone(),
        };
        let openrouter = AccountCredential::OpenRouter {
            api_key,
            label: "or".into(),
        };
        let responses = r#"{"model":"or-free","input":"hi"}"#;
        for (credential, path, body) in [
            (claude, "/v1/messages", OPUS),
            (openrouter.clone(), "/v1/messages", r#"{"model":"or-free"}"#),
            (openrouter, "/v1/responses", responses),
        ] {
            let account = AccountConfig {
                name: "a".into(),
                credential,
            };
            let mut state = test_state("http://127.0.0.1:9", vec![account]);
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            state.events = Some(tx);
            let mut request = client_request(body);
            *request.uri_mut() = path.parse().expect("uri");
            let response = forward(&state, request).await;
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path} {body}");
            let mut ended = Vec::new();
            while let Ok(event) = rx.try_recv() {
                if let ActivityEvent::RequestFinished {
                    account, status, ..
                } = event
                {
                    ended.push((account, status));
                }
            }
            assert_eq!(ended, [(Some("a".to_string()), 502)], "{path} {body}");
        }
    }

    /// Trace T1 3c "all lanes failed": one answer from the walked lanes.
    #[test]
    fn a_failed_walk_combines_its_lanes_into_one_answer() {
        let secs = Duration::from_secs;
        let window = |retry: Option<u64>, eligible| ExhaustInfo {
            retry_after: retry.map(secs),
            kind: select::ExhaustionKind::WindowBlocked,
            eligible,
        };
        let park = |expiry: u64, upstream_mandated, eligible| ExhaustInfo {
            retry_after: Some(secs(expiry)),
            kind: select::ExhaustionKind::CooldownBlocked {
                min_expiry: secs(expiry),
                upstream_mandated,
            },
            eligible,
        };
        // One lane: its own answer, unchanged.
        assert_eq!(
            combine_exhaustion(&[window(Some(100), 2)]),
            window(Some(100), 2)
        );
        assert_eq!(combine_exhaustion(&[park(3, false, 1)]), park(3, false, 1));
        // Any lane cooldown-blocked: the soonest park and ITS mandate, even
        // when a window lane resets sooner; eligible is the sum.
        assert_eq!(
            combine_exhaustion(&[window(Some(1), 1), park(600, true, 1), park(2, false, 2)]),
            park(2, false, 4)
        );
        assert_eq!(
            combine_exhaustion(&[park(2, false, 1), park(1, true, 1)]),
            park(1, true, 2)
        );
        // Windows only: the soonest lane reset; an unknown one hides nothing.
        assert_eq!(
            combine_exhaustion(&[window(None, 0), window(Some(100), 1), window(Some(50), 2)]),
            window(Some(50), 3)
        );
    }

    /// A failed walk whose answer is an upstream-mandated cooldown (the 429
    /// path): on a tie for the soonest park the mandated park wins, whatever
    /// the lane order, and the `retry-after` is the soonest honest wait over
    /// every walked lane — a window-blocked lane's reset included — while
    /// `min_expiry` stays the soonest park. A non-mandated answer (the grace
    /// park / 502 path) is unchanged.
    #[test]
    fn a_failed_walks_mandated_429_answers_the_soonest_honest_wait() {
        let secs = Duration::from_secs;
        let window = |retry: Option<u64>, eligible| ExhaustInfo {
            retry_after: retry.map(secs),
            kind: select::ExhaustionKind::WindowBlocked,
            eligible,
        };
        let park = |expiry: u64, upstream_mandated, eligible| ExhaustInfo {
            retry_after: Some(secs(expiry)),
            kind: select::ExhaustionKind::CooldownBlocked {
                min_expiry: secs(expiry),
                upstream_mandated,
            },
            eligible,
        };
        let mandated = |expiry: u64, retry: u64, eligible| ExhaustInfo {
            retry_after: Some(secs(retry)),
            kind: select::ExhaustionKind::CooldownBlocked {
                min_expiry: secs(expiry),
                upstream_mandated: true,
            },
            eligible,
        };
        assert_eq!(
            combine_exhaustion(&[park(5, false, 1), park(5, true, 1)]),
            park(5, true, 2)
        );
        assert_eq!(
            combine_exhaustion(&[park(5, true, 1), park(5, false, 1)]),
            park(5, true, 2)
        );
        assert_eq!(
            combine_exhaustion(&[park(600, true, 1), window(Some(100), 2)]),
            mandated(600, 100, 3)
        );
        assert_eq!(
            combine_exhaustion(&[window(None, 1), park(600, true, 1), window(Some(900), 1)]),
            mandated(600, 600, 3)
        );
        assert_eq!(
            combine_exhaustion(&[window(Some(1), 1), park(8, false, 1)]),
            park(8, false, 2),
            "the 502 path keeps the soonest park"
        );
    }

    /// The walk-wide sweep check (trace T1 3c): with one lane it is exactly
    /// the lane's heuristic-degraded mode and candidate count; across lanes a
    /// lane that serves normally vetoes it, and a lane with no leasable
    /// candidate (or no member) neither arms nor vetoes it.
    #[test]
    fn the_sweep_check_spans_the_walk() {
        let state = pool_state(
            "http://127.0.0.1:9",
            vec![
                oauth_account("lent", "at-lent"),
                oauth_account("s", "at-s"),
                oauth_account("t", "at-t"),
            ],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "lent", "key:k-1");
                assign(c, "t", "key:k-1");
            },
        );
        let params = state.select_params();
        let scope = select::RequestScope::NonFable;
        let claude = Some(BackendGroup::Claude);
        let key = Lane::new(claude, PoolId::for_key("k-1"));
        let shared = Lane::shared(claude);
        let empty = Lane::new(claude, PoolId::for_key("k-9"));
        let now = SystemTime::now();
        let check = |lanes: &[Lane]| {
            walk_sweep_state(
                &state.pool.snapshot(),
                &params,
                lanes,
                scope,
                SystemTime::now(),
            )
        };
        state.pool.record_429(&AccountId("lent".into()), None, now);
        state.pool.record_429(&AccountId("t".into()), None, now);
        let snapshot = state.pool.snapshot();
        assert_eq!(
            check(std::slice::from_ref(&key)),
            (
                select::heuristic_degraded_mode_in(&snapshot, &params, &key, now),
                select::degraded_candidate_count_in(&snapshot, &params, &key, scope, now)
            )
        );
        assert_eq!(check(std::slice::from_ref(&key)), (true, 2));
        // `shared` serves normally: no lockout, whatever the key lane says.
        assert_eq!(check(&[key.clone(), shared.clone()]), (false, 3));
        // `shared` over its ceiling: nothing leasable there, the lockout holds.
        record_7d(&state, "s", 1.0);
        assert_eq!(
            check(&[key.clone(), empty.clone(), shared.clone()]),
            (true, 2)
        );
        // Every lane heuristic-parked: the union of their candidates.
        record_7d(&state, "s", 0.1);
        state.pool.record_429(&AccountId("s".into()), None, now);
        assert_eq!(check(&[key, shared]), (true, 3));
    }

    /// Pass 2 leases an UNSWEPT candidate from a lane it ranked as having one
    /// (`.prd/28` trace T1 3c): `key:k-1` holds A (429'd by this request,
    /// the sooner park) and B (not), `shared` holds S (not); every lane is
    /// heuristic-parked, so pass 1 serves nothing. The degraded pick in
    /// `key:k-1` must not hand A back.
    #[test]
    fn pass_two_leases_an_unswept_candidate_of_its_lane() {
        let state = pool_state(
            "http://127.0.0.1:9",
            vec![
                oauth_account("a", "at-a"),
                oauth_account("b", "at-b"),
                oauth_account("s", "at-s"),
            ],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "a", "key:k-1");
                assign(c, "b", "key:k-1");
            },
        );
        let now = SystemTime::now();
        state
            .pool
            .record_429(&AccountId("a".into()), None, now - Duration::from_secs(4));
        state.pool.record_429(&AccountId("b".into()), None, now);
        state.pool.record_429(&AccountId("s".into()), None, now);
        let swept: HashSet<AccountId> = [AccountId("a".into())].into_iter().collect();
        let order = state.pool_routing.order_for("k-1");
        let lease = acquire_walk(
            &state,
            &order,
            Some(BackendGroup::Claude),
            &state.select_params(),
            select::RequestScope::NonFable,
            &swept,
            &[],
        )
        .expect("pass 2 serves");
        assert_eq!(lease.account_id(), &AccountId("b".into()));
        assert_eq!(lease.lane().pool, PoolId::for_key("k-1"));
    }

    /// The cooldown of an account that refused this request can end while the
    /// request is still under way. One that did not refuse it comes first.
    #[test]
    fn a_reasoning_holder_that_refused_the_request_is_not_tried_again_first() {
        let accounts = vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")];
        let state = pool_state("http://127.0.0.1:9", accounts, |_| {});
        tick_moves_current(&state, "a", "b");
        let order = state.pool_routing.order_for("local");
        let holder = AccountId("a".into());
        for (swept, served) in [(vec![], "a"), (vec![holder.clone()], "b")] {
            let lease = acquire_walk(
                &state,
                &order,
                Some(BackendGroup::Claude),
                &state.select_params(),
                select::RequestScope::NonFable,
                &swept.into_iter().collect(),
                std::slice::from_ref(&holder),
            );
            let lease = lease.expect("an account serves");
            assert_eq!(lease.account_id(), &AccountId(served.into()));
        }
    }

    /// The request loop's routing invariant (trace T1 3d): a lease from a lane
    /// of the walk is refused (500) when the leased account's pool is not the
    /// lane's pool, when the lane is outside the walk, or when the credential
    /// is of another group.
    #[test]
    fn the_routing_invariant_checks_the_walk_the_pool_and_the_group() {
        let claude = Some(BackendGroup::Claude);
        let account = AccountId("a".into());
        let order = [PoolId::for_key("k-1"), PoolId::shared()];
        let key = Lane::new(claude, PoolId::for_key("k-1"));
        let check = |lane: &Lane, pool: &PoolId, leased: BackendGroup| {
            lease_mismatch(&account, lane, pool, leased, claude, &order)
        };
        assert_eq!(check(&key, &key.pool, BackendGroup::Claude), None);
        assert_eq!(
            check(&key, &PoolId::shared(), BackendGroup::Claude).as_deref(),
            Some("a is in pool shared but was leased from lane claude/key:k-1")
        );
        let outside = Lane::new(claude, PoolId::for_key("k-2"));
        assert!(check(&outside, &outside.pool, BackendGroup::Claude)
            .is_some_and(|m| m.contains("outside the request's walk")));
        assert!(check(&key, &key.pool, BackendGroup::Codex)
            .is_some_and(|m| m.contains("but request routed to")));
    }

    /// A 7d reading for `account` resetting `resets_in` from now.
    fn record_7d_resetting(state: &AppState, account: &str, utilization: f64, resets_in: u64) {
        let now = SystemTime::now();
        let reading = rl_headers::ParsedRateLimitHeaders {
            seven_day: Some(rl_headers::WindowReading {
                utilization,
                resets_at: now + Duration::from_secs(resets_in),
            }),
            ..Default::default()
        };
        state
            .pool
            .record_headers(&AccountId(account.into()), &reading, now);
    }

    /// The `retry-after` seconds of a 429.
    fn retry_after_secs(response: &Response) -> u64 {
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        response
            .headers()
            .get("retry-after")
            .expect("retry-after")
            .to_str()
            .expect("ascii")
            .parse()
            .expect("seconds")
    }

    /// With no pools, the window-blocked 429's `retry-after` is what
    /// `origin/main` 334e9f7 answers for the same snapshot (its pool-wide
    /// `soonest_reset`, select.rs:1180-1193 there) whenever the request's
    /// lane holds every account with a reset: routing off, or one backend
    /// group. With routing on and another group resetting sooner, the answer
    /// is the request's own group's reset — trace rev 3's recorded change
    /// (a Codex reset no longer answers a Claude request).
    #[tokio::test]
    async fn a_poolless_window_429_answers_as_before_within_its_group() {
        let upstream = "http://127.0.0.1:9"; // never reached
                                             // Routing off: every account is the legacy lane's.
        let state = pool_state(
            upstream,
            vec![oauth_account("a", "at-a"), codex_account("cx", "at-cx")],
            |c| c.routing.enabled = false,
        );
        record_7d_resetting(&state, "a", 1.0, 5 * 3_600);
        record_7d_resetting(&state, "cx", 1.0, 2 * 3_600);
        let response = forward(&state, client_request(OPUS)).await;
        let secs = retry_after_secs(&response);
        assert!(
            (7_190..=7_200).contains(&secs),
            "soonest of all, got {secs}"
        );

        // Routing on, one group: the same pool-wide minimum.
        let state = pool_state(
            upstream,
            vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
            |_| {},
        );
        record_7d_resetting(&state, "a", 1.0, 5 * 3_600);
        record_7d_resetting(&state, "b", 1.0, 2 * 3_600);
        let response = forward(&state, as_tenant(client_request(OPUS), "k-1")).await;
        let secs = retry_after_secs(&response);
        assert!(
            (7_190..=7_200).contains(&secs),
            "soonest of all, got {secs}"
        );

        // Routing on, two groups (trace rev 3): Claude answers its own reset,
        // where 334e9f7 answered the sooner Codex one.
        let state = pool_state(
            upstream,
            vec![oauth_account("a", "at-a"), codex_account("cx", "at-cx")],
            |_| {},
        );
        record_7d_resetting(&state, "a", 1.0, 5 * 3_600);
        record_7d_resetting(&state, "cx", 1.0, 2 * 3_600);
        let response = forward(&state, client_request(OPUS)).await;
        let secs = retry_after_secs(&response);
        assert!(
            (5 * 3_600 - 10..=5 * 3_600).contains(&secs),
            "the Claude lane's own reset, got {secs}"
        );
    }

    /// A poll (not response headers) puts A, K's warm current, over its 7d
    /// ceiling. The lease fast path leaves the ceiling to the evaluation
    /// tick, so K's next request is still served by A — exactly as a warm
    /// `shared` current is today — and after the tick K is served from
    /// `shared`. Response headers would move it at once (scenario 3); these
    /// answers carry none.
    #[tokio::test]
    async fn a_polled_ceiling_moves_a_warm_lane_at_the_tick_as_shared_does() {
        let poll_over_ceiling = |state: &AppState, account: &str| {
            let now = SystemTime::now();
            let usage = crate::scheduler::usage::UsageSnapshot {
                seven_day: Some(rl_headers::WindowReading {
                    utilization: 1.0,
                    resets_at: now + Duration::from_secs(86_400),
                }),
                scoped: Vec::new(),
            };
            state
                .pool
                .record_usage(&AccountId(account.into()), &usage, now);
        };
        let tick = |state: &AppState| {
            let params = state.select_params();
            for lane in crate::proxy::server::eval_lanes(&state.pool, true) {
                state.pool.evaluate_in(
                    &lane,
                    &params,
                    SystemTime::now(),
                    select::RequestScope::NonFable,
                );
            }
        };
        let headerless = |shared: &MockShared, n: usize| {
            let mut script = shared.script.lock().expect("lock");
            for _ in 0..n {
                script.push_back(Scripted::RequireBearer {
                    accept: &["at-a", "at-s"],
                    body: "{}",
                });
            }
        };

        // K's dedicated lane.
        let shared = MockShared::default();
        headerless(&shared, 3);
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("s", "at-s")],
            |c| {
                c.client_keys.push(live_key("k-1"));
                assign(c, "a", "key:k-1");
            },
        );
        let k = || as_tenant(client_request(OPUS), "k-1");
        assert_eq!(forward(&state, k()).await.status(), StatusCode::OK);
        poll_over_ceiling(&state, "a");
        assert_eq!(forward(&state, k()).await.status(), StatusCode::OK);
        tick(&state);
        assert_eq!(forward(&state, k()).await.status(), StatusCode::OK);
        assert_eq!(
            bearers(&shared),
            ["Bearer at-a", "Bearer at-a", "Bearer at-s"]
        );

        // The same sequence on a `shared` lane with no pools.
        let shared = MockShared::default();
        headerless(&shared, 3);
        let upstream = spawn_mock(shared.clone()).await;
        let state = pool_state(
            &upstream,
            vec![oauth_account("a", "at-a"), oauth_account("s", "at-s")],
            |_| {},
        );
        assert_eq!(forward(&state, k()).await.status(), StatusCode::OK);
        assert_eq!(bearers(&shared), ["Bearer at-a"]);
        poll_over_ceiling(&state, "a");
        assert_eq!(forward(&state, k()).await.status(), StatusCode::OK);
        tick(&state);
        assert_eq!(forward(&state, k()).await.status(), StatusCode::OK);
        assert_eq!(
            bearers(&shared),
            ["Bearer at-a", "Bearer at-a", "Bearer at-s"]
        );
    }
}
