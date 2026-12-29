# llmux — Spec

llmux routes Claude Code (Messages), Codex CLI (Responses) and Antigravity (Gemini API) through one account scheduler. The Rust daemon keeps the caller's protocol distinct from the backend. Claude models on the Responses and Gemini API frontends use the official Claude Agent SDK.

Historical note: proxy/OAuth mechanics began from [KarpelesLab/teamclaude](https://github.com/KarpelesLab/teamclaude) (MIT), while the current shipped implementation is Rust.

Status: **shipped** (current `0.2.x`; Homebrew formula `2lab-ai/tap/llmux`).
This document records the currently implemented contract, not a future target.

## Problem

One Claude Max subscription caps out (5h session window, 7d weekly window). Users with multiple
subscriptions burn time manually switching accounts, and naive rotation wastes quota: windows
reset on fixed timestamps, so quota left unspent when a window resets is lost forever.

A second operational problem appeared during dogfooding: Claude Code sessions are long-lived, but
subscription OAuth access tokens expire around 8h. If the proxy is not kept alive and refreshing
idle accounts, users are forced to re-login. Therefore v0.1 is a **daemon-first** local proxy, not
only a foreground process.

**Amendment 2026-10-08 — positioning, not behavior.** A three-engine documentation review restated the user-facing order in which llmux's value is discovered: (1) several Claude subscriptions visible at once (Islands); (2) a Codex subscription makes GPT a native Claude Code agent — a `.claude/agents/*.md` `model:` id is routed per request, and the result returns to the parent (measured 2026-10-08); (3) Grok makes a three-model review of one change possible — project configuration, not a bundled command; (4) account choice within a provider group before quota expires; (5) the emergent property: the harness stays, the model is a setting; (6) the same pool serves Codex CLI; (7) one central daemon with per-computer attribution is a bonus, not a marketing claim; (8) the raw request viewer is an expert entry in its own right. Implementation and non-goals are unchanged; cross-CLI configuration sync remains a non-goal until specified.

## Goals (implemented)

1. **Two unmodified client frontends** — Claude Code uses `ANTHROPIC_BASE_URL=http://localhost:<port>`;
   `llmux run --codex` supplies a session-only Codex provider at `/v1/responses`. Both retain
   their own client tools and permissions; llmux does not synchronize client settings.
2. **Quota-maximizing scheduling, not plain rotation** — exploit window expiry ("토큰의 유통기한"):
   score each account by *usable burst now × weekly-quota perishability*, so quota that resets
   soon (and would otherwise be lost) is burned first while long-runway accounts are preserved.
3. **Session stickiness with a perishability override** — stay on the current account while
   eligible, switching only on threshold/expiry/429/manual switch, or when another account is
   worth clearly more (ban-risk + prompt-cache-locality mitigation; see Risks). Never per-request.
4. **Daemon-first operation** — `llmux run` auto-starts a detached server when needed; the
   server keeps polling/refreshing tokens even when no dashboard is attached.
5. **Observable control surface** — `llmux status` is herdr-style, and `llmux dashboard`
   attaches to an already-running daemon instead of attempting to bind the port again.
6. **Provider abstraction with a working Codex provider** — incoming Anthropic Messages keeps the native
   Claude path; OpenAI Codex (ChatGPT subscription via `llmux login --codex` or
   `~/.codex/auth.json`) is selected by the request's `model` under default model→group routing,
   with a config-driven fallback (`codex.default_model`, default `gpt-5.6-sol`). Grok,
   OpenRouter and Gemini have separate subscription or API transports.
7. **brew-installable stable + preview** — `brew install 2lab-ai/tap/llmux` (stable) and
   `brew install 2lab-ai/tap/llmux-preview` (rolling preview).

## Non-goals (v0.1)

**Browser amendment, 2026-12-16.** The browser exclusion below describes v0.1.
The separate [session viewer](26-web-session-dashboard.md) and
[role-based console](30-web-console.md) run from source beside the daemon.
They use a web-only roster for access and the existing client keys for routing.
The daemon remains the authority for subscription and scheduler writes.


- No hosted subscription brokerage. One human’s own accounts, with local or remote clients
  and issued client keys; see [remote CLI](13-remote-cli.md).
- No analytics database. The daemon's own dashboard is terminal-native ratatui; the browser
  console is a separate service (amendment above).
  Amended (keys-history K): one LOCAL SQLite file holds per-tenant keys usage metadata so the
  `keys` tab can answer windowed/filtered questions across restarts. Still no analytics service,
  no exporter — and no prompt/response content in it.
- No general task-content routing (claude-code-router). Narrow compatibility exception
  ([27](27-claude-code-harness-requests.md)): recognized Claude Code harness requests in a
  Codex main session use configurable Opus→terra/Sonnet→terra/Haiku→luna aliases (monitors
  separately default to Luna); in a Grok main session they stay on the `grok` alias at a
  lowered effort. The session's warmup, or proven launcher context for exact startup
  quota/title requests, supplies the main provider before the first main turn. This is
  harness compatibility, not arbitrary task-content routing.
- No local-model backend. The Gemini API client and the Gemini Cloud Code backend are
  supported; Claude Code requests for that backend are refused locally.
- Codex/Grok support the bounded inline images and client tools in FR4, not arbitrary
  multimodal Messages parity. URL images, unknown blocks, and unsupported media return local 400.
- No ciphertext replay cache for Messages translation, exact local image token counting, or
  guaranteed Anthropic-equivalent generation/billing cap on subscription Responses gateways.
  Native Codex Responses preserves caller-supplied encrypted reasoning and full history.
- Besides Messages, `/v1/responses` (alias `/responses`) and `/v1/models` are supported.
  Legacy translated text/tool-only `count_tokens` is a labeled local estimate; image counts
  return 400; unsupported legacy translated endpoints return 501. Stored Responses history,
  `previous_response_id`, conversation handles and background jobs are not implemented.

## Functional requirements

### FR1 — Proxy core
- HTTP server on configurable port (default **3456**, teamclaude-compatible).
- Forward Anthropic-shaped requests to a selected account/provider, rewriting auth:
  strip client `x-api-key`/`authorization`, inject selected account credential.
- Strip hop-by-hop headers; drop `accept-encoding` (avoid decompression mismatch).
- `POST /v1/responses` and `/responses` accept full-transcript OpenAI requests;
  `GET /v1/models` returns an OpenAI-shaped catalog, while `/llmux/models` retains metadata.
  Bearer and `x-api-key` use the same tenant resolver. Explicit malformed/conflicting/unknown
  OpenAI credentials fail even on loopback; absent credentials retain local legacy access.
- SSE streaming with backpressure and client-disconnect detection.
  - Native Claude Messages normalizes model aliases/context suffixes/foreign thinking,
    then relays response bytes and observes usage.
  - Codex path transforms OpenAI Responses SSE into Anthropic Messages SSE.
- `POST /v1/oauth/token` is relayed raw (Claude Code's own token refresh passes through).
- Control endpoints:
  - `GET /llmux/status` — compact scheduler/account JSON.
  - `GET /llmux/dashboard` — superset document for attach-mode TUI.
  - `POST /llmux/switch` — manual account switch.
  - `POST /llmux/shutdown` — graceful daemon stop.
- Optional per-request file logging with credential masking.

### FR2 — Account model
- Account types: `oauth` (Claude subscription), `apikey` (Anthropic API key), `codex`
  (ChatGPT subscription), `grok` (xAI subscription) and `openrouter` (OpenRouter API key).
- Sources: PKCE OAuth login (browser flow), API-key login, import from
  `~/.claude/.credentials.json`, import from teamclaude config, import from Codex auth.json,
  inline JSON.
- Dedup by `account_uuid` for Claude OAuth, `account_id` for Codex, or name for API keys.
- Config at `~/.config/llmux.json` (`$LLMUX_CONFIG` override), mode 0600,
  atomic read-merge-write so server and CLI may write concurrently.
- Token refresh (Claude OAuth, Codex, Grok, Gemini):
  - Request-time refresh when near expiry or after one 401.
  - One refresh per refresh token at a time; it runs to the config write even if the client that
    needed it is gone.
  - Background daemon refresh when remaining lifetime drops below `scheduler.refresh_ahead_secs`
    (default 7h), so idle subscriptions do not silently expire.
  - `last_refresh_ms` and `expires_at_ms` are persisted and surfaced in status/dashboard.

### FR3 — Scheduler (the differentiator)
Per-account state, two quota windows each (5h session, 7d weekly):
- **Passive tracking**: parse Anthropic `anthropic-ratelimit-unified-*` headers and Codex
  `x-codex-{primary,secondary}-*` headers from upstream responses.
- **Active tracking (Claude OAuth accounts)**: poll `GET /api/oauth/usage` per account on an
  interval (default 5 min, backoff ladder on failure) so idle Claude accounts have fresh state.
- Window state expires by wall clock: when a reset timestamp passes, the window reads as empty.

Selection algorithm (pure over a snapshot; re-evaluated on ineligibility and a 60s tick):
1. Eligibility: healthy auth, not cooling down (429 park), 5h utilization ≤ `five_hour_max`
   (default 0.90), 7d utilization ≤ `seven_day_max` (default 0.99), usage data not stale.
   Codex is exempt from usage-staleness because it has no poller; its 5h/7d gates still apply if
   `x-codex-*` headers have been observed.
2. **Score = `servable_now × urgency`**, ranked descending. `servable_now = min(5h headroom,
   7d headroom)`; `urgency` ramps linearly across the 7d window (capped 4×) so an account whose
   weekly quota resets soon — and is still usable — outranks a long-runway one. Tiebreaks: lower
   5h utilization, then soonest 7d reset, then stable id. (Full derivation:
   `.prd/09-scheduler-perishability.md`.)
3. **Stickiness with override**: stay on the eligible current unless another account's score beats
   it by `SWITCH_MARGIN` (25%), then switch to burn the perishable quota.
4. **Backend grouping**: with `routing.enabled` (default) only same-group accounts compete, each
   group keeps its own sticky pick; with routing off, Codex accounts rank last as a cross-group
   overflow pool.
5. On 429: honor `retry-after`; persistent failure → cooldown + switch.
6. All accounts exhausted → respond 429 with the soonest reset as `retry-after`.
7. Cooldowns self-heal: a retry-after-less park when fresh usage data shows capacity; a
   `retry-after` park when fresh usage data shows the quota was replenished (the weekly reading
   fell at least 10 points and has room) or a reset was redeemed through llmux.
8. Never switch accounts mid-stream; in-flight requests pin their account.

### FR4 — Providers

#### Anthropic passthrough
For incoming Messages: native Anthropic transport with auth/header rewriting, model
normalization and unsigned foreign-thinking removal; response bytes pass through unchanged.
For incoming Responses: use the pinned Claude Agent SDK with isolated environment and selected
account. Preserve full transcripts, external client-tool roundtrips, images and structured output;
caller tools execute in Codex. Supported controls and explicit refusals are defined in
[the frontend contract](21-codex-frontend.md) and [compatibility matrix](../docs/provider-compatibility.md).

#### OpenAI Codex provider (working)
- Added via `llmux login --codex` (ChatGPT OAuth) or imported from Codex CLI credentials
  (`~/.codex/auth.json`), using ChatGPT OAuth tokens.
- Upstream: `POST https://chatgpt.com/backend-api/codex/responses`.
- Recognized requested Codex models take precedence; otherwise the fallback is `codex.default_model` (default **`gpt-5.6-sol`**), with optional `fast`
  (`service_tier: "priority"`) and `reasoning_effort` — all settable live from the dashboard.
- Incoming OpenAI Responses preserves native history, custom/namespaced tools and encrypted
  reasoning, with stream/JSON aggregation and compatibility reporting.
- Incoming Anthropic Messages is translated to OpenAI Responses input:
  - Top-level `system` and message-level `role:"system"` are folded into `instructions`; Codex
    rejects `role:"system"` input items.
  - `tool_use` ↔ `function_call`, `tool_result` ↔ `function_call_output`.
  - Responses SSE is transformed back into Anthropic SSE (`message_start`, text/thinking/tool
    blocks, `message_delta`, `message_stop`).
- Parses `x-codex-primary/secondary-*` quota headers into the same 5h/7d windows.
- Refreshes tokens via `auth.openai.com/oauth/token` and persists them.

#### Messages-to-Responses compatibility — Codex and Grok

- Both adapters preserve PNG/JPEG/WebP in user content and nested user tool results.
  Codex also accepts GIF; Grok converts single-frame GIFs to PNG. Preserve
  text/image order. Validate MIME, nonempty base64, decoded size ≤20 MiB, roles, and tool
  structure. URL images are never downloaded; unsupported/unknown content returns local 400,
  not silent loss or implicit provider fallback. Failed tool results retain an error marker.
- Tool choices map `auto`/`any`/`none` to `auto`/`required`/`none`; `tool{name}` maps to a flat
  function selector naming an existing tool. `disable_parallel_tool_use` is inverted. Both
  providers without tools omit all three tool-control fields; malformed choices do not become `auto`.
- Codex omits positive-integer `max_tokens` with issue `max_tokens`. Grok forwards it unchanged
  as `max_output_tokens` with issue `max_tokens_semantics`: the 2026-09-11 `grok-4.6` fixture
  capped visible output at 16 but reported output 302 / reasoning 286. This is not a proven
  total-generation budget or billing cap. Invalid values return 400; no fabricated truncation,
  limit clamping, or subtraction of reasoning usage to appear within the requested cap.
- Non-null `temperature`/`top_p`/`top_k` and nonempty `stop_sequences` return local 400
  (except recognized monitor closing-tag and session-title default-temperature adapters;
  strict mode still validates original controls);
  public-API support is not subscription-gateway proof. Empty stop sequences are vacuous;
  malformed stop sequences return 400. Top-level `thinking` configuration is shape-validated
  then omitted with omission/warning `thinking_config` (strict: 400). Neither its `budget_tokens`
  nor disabled reasoning is enforced. Counts produce no inference-only omission warnings.
  This covers known controls only, not every present or future Anthropic field.
- If thinking was requested, the client can return each gateway's encrypted reasoning in
  a provider-labelled `thinking.signature`. Replay only to the same provider, in place.
  Omit other `thinking` and `redacted_thinking` blocks with diagnostics. Refuse either on
  non-assistant roles. See [prior reasoning](../docs/responses-compatibility/spec.md#r4--prior-reasoning).
- Default `X-Llmux-Compatibility: compat` (also absent header) permits only these enumerated
  losses. `X-Llmux-Omitted-Fields` lists actual omissions;
  `X-Llmux-Compatibility-Warnings` also includes Grok's `max_tokens_semantics`. A structured
  WARN records provider/fields/request id. These are machine-readable diagnostics, not proof
  of a client-visible warning. `X-Llmux-Compatibility: strict` rejects any issue before
  upstream calls or credential refresh; invalid policy values return 400.
- Text/tool-only `count_tokens` uses the translated Codex/Grok prompt, including tool and
  output schemas. It returns a local `o200k_base` estimate, minimum one, marked
  `X-Llmux-Token-Count: estimate`. Malformed input, audio and images return 400. No network
  call or credential refresh. Gemini and OpenRouter retain their legacy estimates.
- Upstream incomplete output-limit termination maps to `stop_reason: max_tokens` with partial
  text and usage intact; other incomplete reasons become SSE error / aggregate HTTP 502.
  Truncated tool arguments must never become an executable repaired `{}` call. Valid upstream
  text, reasoning summaries, and tool calls are not heuristically scrubbed or reclassified.
- Grok omits `prompt_cache_key`: routing scope on its gateway is unverified. Translated
  Codex requests key on the shared tool or instruction prefix. Native Codex requests
  keep the caller's cache key. See `tests/e2e/coding_turns.rs` for the two-turn checks.

Normative detail, official source pins, and bounded synthetic gateway receipts (`gpt-5.6-sol` /
`grok-4.6`, 2026-09-11): [operational compatibility reference](../docs/operational-reference.md#codex--grok-compatibility-contract).
Public Responses schemas alone are not evidence of subscription-endpoint equivalence.

### FR5 — CLI
`llmux <cmd>`:
- `server` — foreground server; TUI when TTY, plain logs otherwise. If a daemon already runs, it
  attaches instead of attempting to bind the port.
- `dashboard` — attach-mode dashboard client; polls the daemon and renders the same layout.
- `run [--codex] [--force] [--no-model-picker] [-- args]` — ensure the local daemon is
  running, then spawn `claude` or `codex` against its matching endpoint. Catalog injection is
  session-only; pass-through arguments, cwd and exit/signal status are retained. `--force`
  restarts a same-version local daemon; remote mode never starts/restarts a local daemon.
- `stop` — graceful daemon shutdown. `restart` — drain and respawn from this binary.
- `login [--api|--codex]`, `import [--from PATH|--json J]`, `env`, `status`, `accounts [-v]`,
  `remove <name>`, `api <path>`.

### FR6 — TUI / dashboard
- Endpoint origin is independent of backend: OpenAI rows use dark gray (RGB(40,40,40) in the TUI); Anthropic rows
  retain the existing background. Origin survives failures/cancellation, persistence, attached
  TUI and native Islands; missing legacy fields default to Anthropic.
- Rich ratatui dashboard: account table grouped by provider and sorted by name, or by next pick
  with `o` ([19](19-tui-accounts-sort-detail.md)); quota bars; reset countdown + local reset time;
  per-account in-flight and totals; scheduler pane; poller health; request/min; activity pane.
  Token expiry and last refresh are in the detail pane and the account modal; logs are a tab (`l`).
- Attach mode: `llmux dashboard` displays `attached → pid N`; `q` exits client only;
  `a` opens the accounts tab, where `s` + arrows + Enter switches account through
  `POST /llmux/switch`. Adding, removing and pausing accounts work attached too; only `R`
  (reload the config file) is local.

## Distribution & release

- `justfile`: `check` (fmt + clippy -D warnings + Rust tests), `build`, `check-bridge`
  (actual pinned SDK tests after locked npm install). CI runs both Rust and bridge tests.
- Claude-through-Codex requires Node.js 18+ and npm on the daemon host. The binary embeds
  the bridge script, manifest and lockfile; first use installs pinned SDK dependencies into
  a private cache. No checkout is required at runtime.
- CI: `ci.yml` (gate), `preview.yml` (prerelease tag `preview-<date>-<sha>`, 4 binaries),
  `release.yml` (stable tag `v*`; Cargo.toml version must match tag).
- Tap: `2lab-ai/homebrew-tap` renders `llmux-preview.rb` and `llmux.rb` from templates.
- `--version` reports `llmux <semver> (<channel> <build-id>)`, e.g. `(stable v0.2.1-…)`.

## Acceptance (verified)

Against mock upstreams and live dogfood:
1. Anthropic passthrough request returns byte-identical body; auth rewritten.
2. SSE stream passes through intact under chunk fragmentation.
3. Threshold crossing and 429s trigger switch without interrupting in-flight requests.
4. Scheduler picks the highest-scoring (perishability-weighted) eligible account, burning
   soon-to-reset quota first and proactively switching off a long-runway current.
5. Expired access token refreshes once/coalesces and persists.
6. Background refresh renews idle tokens before expiry and surfaces `last_refresh_ms`.
7. Imports: teamclaude, `~/.claude/.credentials.json`, Codex `~/.codex/auth.json`.
8. Codex provider serves real Claude Code traffic; `message_start.model` reports `gpt-5.5`.
9. Codex mid-conversation system messages are folded into instructions, avoiding
   `400 System messages are not allowed`.
10. Dashboard endpoint + attach-mode TUI share one view-model and support manual switching.
11. Preview and stable Homebrew formulae install; `brew test 2lab-ai/tap/llmux` passes.
12. Actual installed Codex CLI executes external tools against both Codex and Claude SDK
    backends; SDK policy rejection fails over within one request, and endpoint origin persists.
    Corrected preview and installed acceptance evidence: [Codex frontend loop](codex-frontend/loop.md).

## Risks / tensions

- **Undocumented headers**: Anthropic unified headers and Codex `x-codex-*` headers may change.
  Mitigation: usage endpoint for Claude OAuth, 429/retry-after fallback for all providers.
- **Ban risk**: per-request switching is avoided; the tool is single-user / own accounts only.
- **ToS gray zones**: multi-account Claude proxying and Codex subscription tokens outside the
  official CLI are not endorsed. Documented explicitly; no pooling, no resale.
- **Codex backend instability**: the ChatGPT/Codex backend is not a public API. The provider mimics
  the Codex CLI's originator and keeps a narrow minimal surface.

## Provenance

- Historical proxy/OAuth mechanics and import compatibility: KarpelesLab/teamclaude (MIT).
- Scheduler: 2lab-ai/soma-work `src/oauth/auto-rotate.ts`.
- Session-stickiness rationale: snipeship/ccflare `docs/load-balancing.md`.
- Provider translation references: ollama `anthropic/anthropic.go`, ChatMock, CLIProxyAPI.
- Daemon/attach conventions + brew pipeline: 2lab.ai herdr / herdr-mx + 2lab-ai/homebrew-tap.

## Amendment 2026-11-10 — one quota window

FR3's 5h session window is gone (owner: "5시간 사용량 … llmux에서도 완전히
삭제해줘"; no provider reports one any more). Each account has one quota window,
the 7d weekly window; eligibility drops the `five_hour_max` gate, `servable_now`
is the 7d headroom, and codex `x-codex-*` headers feed only the weekly window.
See `.prd/18` (amendment 2026-11-10) for every removed surface.
