# llmux — Architecture

Rust, edition 2021. Single binary, tokio multi-thread runtime. Module layout follows herdr's
state/runtime separation: scheduler decisions are pure functions over snapshots, runtime state is
folded into dashboard documents, and provider-specific format conversion is isolated from the
Anthropic passthrough fast path.

## Crate layout

```text
src/
  main.rs              # entry, tokio runtime, command dispatch
  cli/                 # clap commands + command impls
    mod.rs             # server/dashboard/run/stop dispatch, daemon attach decision
    daemon.rs          # probe/spawn/wait/stop helpers (herdr-style client/server)
    run/               # `llmux run` launcher, see "Frontends" below
      mod.rs           # shared launch: endpoint, daemon, catalog fetch, Frontend, spawn
      claude.rs codex.rs agy.rs # one module per client frontend
    login.rs import.rs status.rs accounts.rs api.rs env.rs
  config/              # ~/.config/llmux.json load/save, atomic read-merge-write
    mod.rs schema.rs migrate.rs
  auth/
    oauth.rs           # Claude PKCE flow, token exchange, refresh grant
    codex.rs           # Codex auth.json import + OpenAI token refresh
    refresh.rs         # what every token refresh shares: retry, dead-login verdict, form request
    usage_http.rs      # what every usage reader shares: bounded request, checked address
    profile.rs         # /api/oauth/profile client (email, uuid, tier)
  scheduler/
    mod.rs             # AccountPool: owns state, applies events, leases
    select.rs          # PURE: eligibility + ranking + selection_order + blocking_reason
    window.rs          # QuotaWindow {utilization, resets_at, fetched_at, source}
    headers.rs         # Anthropic unified + Codex x-codex-* header parsing
    usage.rs           # /api/oauth/usage poller (Claude OAuth only, backoff ladder)
  proxy/
    server.rs          # axum listener, /llmux/* control endpoints, background tasks
    forward.rs         # request rewrite, provider dispatch, retry taxonomy, refresh choke point
    refresh.rs         # token refresh jobs: shared per credential, outlive the request, retry waits
    ingress.rs         # client protocol per request: origin, decode, error envelope, native backend, return adapt
    auto_classifier.rs # bounded main-session context + monitor verdict adapter
    internal_requests.rs # scoped utility/subagent signatures and alias mapping
    responses.rs       # OpenAI ingress validation, transcript/tool conversion, SSE/JSON output
    sse.rs             # passthrough + transform relay; SseTransform trait
    logging.rs         # optional request logs, credential masking
  provider/
    mod.rs             # Provider trait: the backends that take Messages as they are
    anthropic.rs       # Anthropic API: body unchanged but for Claude Code's own annotations
    codex.rs           # native Responses + Messages translation to Codex subscription gateway
    claude_sdk.rs      # embedded SDK bootstrap, typed errors, private request process group
    grok.rs openrouter.rs # Grok subscription Responses and OpenRouter Messages
    gemini.rs          # Gemini Cloud Code transport and thought signatures
    responses_request.rs # shared Messages validation and Responses request conversion
    responses.rs       # shared Responses event and aggregate conversion
    messages_out.rs    # the answer to a Messages client: stream events and whole message
  dashboard.rs         # DashboardHub + DashboardDoc (/llmux/dashboard contract)
  key_usage.rs         # durable per-tenant keys usage: SQLite store (bundled), exact
                       # rolling-window + model-filter queries, one-time activity.jsonl
                       # import, GET /llmux/keys/usage document
  tui/
    mod.rs             # local + remote dashboard loops, attach client
    view.rs            # DashboardView: single render input from live state or DashboardDoc
    ui.rs              # ratatui renderer, no fork between local/attach
    activity.rs logs.rs format.rs event.rs
  calendar.rs          # days since the epoch <-> calendar date
  build_info.rs        # channel + build id from env (herdr pattern)
bridge/
  claude-agent.mjs  # actual pinned SDK, full transcript replay and external tool boundary
  package.json package-lock.json # embedded integrity-locked runtime dependencies
tests/
  e2e.rs               # mock upstream + proxy acceptance scenarios
  mock_upstream.rs     # Anthropic/Codex simulators (headers, 429, SSE)
```

## Runtime topology

```text
Claude Code (/v1/messages)       Codex CLI (/v1/responses)       agy (/v1beta/models/…)
  │ ANTHROPIC_BASE_URL              │ llmux provider               │ Gemini API
  └─────────────────┬───────────────┴──────────────────────────────┘
                    ▼
llmux daemon (axum)
  ├─ AccountPool (scheduler state, windows, leases)
  ├─ Provider dispatch
  │   ├─ Claude + Messages  → native Anthropic HTTP
  │   ├─ Claude + other clients → private Node / Claude Agent SDK process → Anthropic
  │   ├─ Gemini            → Cloud Code (native or translated; no Claude Code)
  │   ├─ Codex             → subscription Responses (native or translated ingress)
  │   ├─ Grok              → Messages adapter → subscription Responses
  │   └─ OpenRouter        → native Messages (Responses ingress converts first)
  ├─ Background tasks
  │   ├─ usage poller (Claude OAuth accounts)
  │   ├─ token refresh pass (< refresh_ahead_secs remaining)
  │   ├─ scheduler re-evaluation tick
  │   └─ DashboardHub fold (activity/log/poller/switch state)
  └─ Control API
      ├─ GET  /llmux/status
      ├─ GET  /llmux/dashboard
      ├─ POST /llmux/switch
      └─ POST /llmux/shutdown
```

`llmux run` is a client command: it probes `/llmux/status`, spawns a detached daemon with
`server --no-tui` if none is running, waits until ready, then launches `claude` with
`ANTHROPIC_BASE_URL`; `--codex` instead launches Codex with session-only provider/catalog
settings. Remote mode uses the selected daemon without a local lifecycle action.
`llmux dashboard` is an attach client: it polls `/llmux/dashboard`
and renders the same ratatui layout without binding the proxy port.

## Concurrency model

- `AccountPool` is behind `Arc<RwLock<PoolState>>`; mutations go through event methods
  (`record_headers`, `record_429`, `record_usage`, `switch_to`) that re-validate preconditions
  before applying.
- In-flight requests hold an `AccountLease` (Drop-based guard incrementing/decrementing a
  per-account counter). Switching away never cancels leased requests; the lease pins the
  credential clone for the request lifetime.
- A token refresh is one job of the daemon, for every provider that has one
  (`proxy/refresh.rs`, `RefreshCoalescer`): token grant, then pool and config file in one step
  under the config write lock. Callers with the same refresh token wait for the same job, and
  dropping a caller does not stop it. A provider retires the old refresh token when it answers,
  so a job cut short loses the login. `serve` returns only after the running jobs end
  (`REFRESH_SETTLE_TIMEOUT`).
- The background pass refreshes one account per tick, the soonest to expire. An account that
  failed waits 15 minutes, doubled up to 2 hours (`RefreshRetries`), and does not hold up the rest.
- Config writes are read-merge-write and atomic. Refresh updates include `last_refresh_ms` so the
  UI can prove the daemon is actually maintaining credentials.
- DashboardHub is the single fold target for activity/log/poller/switch events. Both local TUI and
  remote attach render from `DashboardView`, so layout logic is not duplicated.

## Scheduler data flow

```text
Anthropic response headers ──┐
Codex x-codex-* headers ─────┼──> headers.rs ─────┐
/api/oauth/usage poll ───────┘                     ├──> PoolState.windows
429 + retry-after ─────────────────> forward.rs ───┘          │
                                                               ▼
                         select.rs::pick(snapshot, now) — pure, deterministic
                         1 gates: health, cooldown, thresholds, staleness
                         2 stickiness + perishability override (SWITCH_MARGIN)
                         3 rank: max score (servable×urgency) → min 7d reset → id
                                                               │
                         switch_to(expected_current, target)  # CAS-ish, lease guard
```

Two evidence sources feed the same Claude windows; freshest `fetched_at` wins per window. Headers
are authoritative during traffic; the poller covers idle Claude OAuth accounts. If usage data is
stale, a Claude account is ineligible unless all accounts are stale (headers-only fallback). Codex
has no usage poller, so staleness does not gate it; quota thresholds still gate Codex when
`x-codex-*` header evidence exists.

## Provider dispatch and request flow

1. Buffer and preserve the original ingress body; record endpoint origin separately from model
   and provider. OpenAI validation/auth precedes upstream traffic. Metadata normalized for
   activity never replaces the raw client request.
2. Acquire an `AccountLease`. When `routing.enabled` (see `routing.rs`), the request's
   `model` first selects a backend **group** (Claude, Codex, Grok, Gemini or OpenRouter), the
   scheduler is filtered to that group, and the lease is sticky per group. The leased
   credential then determines the provider:
   - `oauth` / `apikey` → native Messages, or the official Claude SDK for Responses ingress.
   - `codex` → native Responses, or Messages-to-Responses conversion.
   - `gemini` → Cloud Code, native for Gemini API or translated via Messages.
   - `grok` / `openrouter` → respective provider adapter; Responses ingress first converts
     to Messages with explicit compatibility validation.

   Routing is **on by default**, so the `model` normally selects the group. With routing disabled
   no group filter is applied: a single legacy current slot is used and codex becomes the
   cross-group overflow pool — the older behavior.
3. For the served Codex/Grok group, validate Messages input and compatibility policy before
   credential refresh or upstream traffic. `validate_request` returns typed `InvalidRequest`
   (local HTTP 400) or a sorted/deduplicated compatibility report. Strict policy rejects any
   report issue. Valid text/tool counts return the local labeled estimate here; image counts
   fail locally. Responses preflight separately validates native/SDK controls and reports
   omissions; strict policy rejects any report before refresh. Native Messages
   Anthropic/OpenRouter paths retain their existing behavior.
4. Refresh credential if near expiry; on one 401, force refresh and retry once. Build request:
   - Claude Messages: normalize model/foreign thinking, inject Bearer or x-api-key.
   - Claude Responses: bootstrap pinned SDK if needed, pass only selected credential and
     transcript into a private process group with isolated HOME/cwd/settings. No fallback HTTP
     implementation; caller tools return to Codex for execution.
   - Codex/Grok: shared Messages→Responses translation with an explicit `ResponsesFlavor`
     argument alongside `RequestPlan`, plus adapter-owned auth/model/effort. Builder validation also protects
     direct callers; only the HTTP layer applies client strict policy and diagnostic headers.
5. Send upstream, classify response, and retry/switch according to taxonomy.
6. Relay response:
   - Incoming Messages / Claude: byte-identity SSE/body relay; usage observed from emitted Anthropic SSE.
   - Incoming Messages / Codex: Responses SSE transform relay; converter emits Anthropic SSE and usage accounting sees
     the emitted events.
   - OpenAI ingress: preserve native Responses SSE at complete record boundaries or convert
     SDK/adapter Messages output back to Responses. The metering relay observes the original
     bytes. At the client boundary, a generated failure uses the announced ID or starts one
     lifecycle if none exists. A partially received tool record cannot confirm a call.
     Disconnect cancels SDK and releases the account lease.
7. Finish activity, record totals, update DashboardHub; persist `endpoint` through TUI/native
   projections. SDK raw upstream legs are labeled bridge transport, not private vendor HTTP.

## Error taxonomy (forward.rs)

| Upstream signal | Action |
|---|---|
| 429 + retry-after | Park that account. If short, wait and retry same account; if long, switch and retry request. |
| Typed SDK organization/hold/verification (403), billing (402) | Fingerprint-guarded account exclusion and same-request switch before streaming; no OAuth refresh. Generic 403 is not this signal. |
| SDK invalid request / model missing | Return 400 / 404; keep account eligible. Late errors terminate the stream without replay. |
| 401 on refreshable account | Force one refresh, retry; second 401 marks auth_failed and switches. |
| 5xx / connect reset / timeout | Transient: return 502/close so client retries. |
| Persistent provider error | Mark account error or return provider-shaped error, depending on retryability. |
| Codex non-2xx with Messages ingress | Wrap body as Anthropic error event/body; never relay raw Codex JSON to Claude Code. |
| Codex 2xx stream without content-type with Messages ingress | Treat as SSE by contract. The live backend omits `content-type`; malformed streams terminate with Anthropic `error`. |

## Config schema (v1)

```jsonc
{
  "version": 1,
  "proxy": { "port": 3456, "api_key": "ta-..." },
  "upstream": "https://api.anthropic.com",
  "codex": {
    "upstream": "https://chatgpt.com/backend-api/codex",
    "token_url": "https://auth.openai.com/oauth/token",
    "default_model": "gpt-5.6-sol",
    "fast": false
  },
  "scheduler": {
    "seven_day_max": 0.99,
    "usage_poll_secs": 300,
    "usage_max_age_secs": 600,
    "refresh_ahead_secs": 25200
  },
  "routing": {            // model→backend-group routing; all keys default-able
    "enabled": true,     // default; false = Codex-as-overflow (no group filter)
    "claude_models": [],  // empty = builtin rules; non-empty replaces them
    "codex_models": [],
    "default_group": "claude",   // unmatched / model-less request lands here
    "on_empty_group": "error"    // "error" = 404 not_found_error; "fallback" = other group
  },
  "accounts": [
    { "name": "a@x.com", "type": "oauth", "account_uuid": "...",
      "access_token": "...", "refresh_token": "...",
      "expires_at_ms": 0, "last_refresh_ms": 0 },
    { "name": "api-1", "type": "apikey", "api_key": "..." },
    { "name": "chatgpt@example.com", "type": "codex", "account_id": "...",
      "access_token": "...", "refresh_token": "...",
      "expires_at_ms": 0, "last_refresh_ms": 0 }
  ]
}
```

`migrate.rs` reads teamclaude's `~/.config/teamclaude.json` and Claude Code's
`~/.claude/.credentials.json`; `auth/codex.rs` reads Codex CLI `~/.codex/auth.json`.

## Shared Codex / Grok translation details (incoming Messages)

`provider::responses_request` validates and converts Messages; `provider::responses` handles
reverse SSE and JSON, and like the Gemini converter writes them through
`provider::messages_out`. Adapters own endpoints, credentials, models and effort. `ResponsesFlavor`
(`Codex` / `Grok`) captures the actual subscription-gateway differences, not public-API parity.
The translator:
- puts only the top-level `system` in `instructions`, excluding a leading billing header.
  An operator message inside the transcript becomes a `developer` item at that position;
- maps legal input roles to `assistant`, `developer`, or `user` and text to
  `input_text`/`output_text`;
- maps valid `tool_use` to `function_call`, and `tool_result` to `function_call_output` with an
  explicit error-text prefix for `is_error: true`;
- preserves valid user PNG/JPEG base64 images, including nested tool-result images, as
  `input_image` with a data-URI `image_url`; ordered multimodal tool outputs use content arrays;
- rejects URL images, invalid base64/MIME/size (>20 MiB decoded), forbidden-role images,
  unknown/unsupported blocks, malformed tool structures and nameless/server tools with field
  paths (no payload contents) in `InvalidRequest`, rather than dropping them;
- translates choices `auto`→`auto`, `any`→`required`, `none`→`none`, `tool{name}`→flat named
  function selector and inverts boolean `disable_parallel_tool_use`. Named tools must exist;
  `any`/`tool` need tools. Both providers' no-tools requests omit `tools`/`tool_choice`/`parallel_tool_calls`;
- omits Codex `max_tokens` with omission/warning `max_tokens`; forwards Grok `max_tokens` exactly
  as `max_output_tokens` with warning `max_tokens_semantics` (not an omission). Positive integer
  validation is not clamping, a total-budget guarantee, or a billing cap;
- rejects non-null `temperature`/`top_p`/`top_k` and nonempty `stop_sequences` with local 400
  (scoped adapters handle monitor closing-tag stops and title default temperature before translation; strict mode checks original controls)
  rather than infer subscription support from public schemas. Empty stop sequences are
  vacuous; malformed values fail. Top-level `thinking` is shape-validated, then omitted with
  `thinking_config` in omissions/warnings (strict: 400), without enforcing `budget_tokens` or
  disabled reasoning. Count validation emits no inference-only omission warnings. This is
  an enumerated-controls contract, not an all-fields compatibility guarantee;
- replays a matching assistant `llmux-rs1:<provider>:…` signature as an opaque reasoning
  item in its original position. The client carries it, not a server-side history cache.
  Other thinking and redacted thinking are omitted and reported, or refused on non-assistant roles;
- sends `stream: true`, `store: false` and the resolved model and effort. Codex alone requests
  encrypted reasoning and optionally priority. Its translated `prompt_cache_key` and `session-id`
  use the same tool or instruction prefix. Grok omits the key because its routing scope is unverified.

`cargo test --test e2e coding_turns::` compares both ingress paths on one synthetic read task.
It also switches providers to check that tool outputs survive while foreign ciphertext does not.

The HTTP boundary consumes `CompatibilityReport { omitted_fields, warnings }`: absent or
`X-Llmux-Compatibility: compat` permits the enumerated losses; `strict` rejects any issue with
400 before refresh/network. Other policy values also fail. Successful responses carry relevant
`X-Llmux-Omitted-Fields` / `X-Llmux-Compatibility-Warnings` lists and structured WARN diagnostics
(provider/field list/request id). Headers are machine-readable; client UI display is not promised.
The count path retains the validated `Prompt` from the same conversion, drops the lease,
then counts translated text and compact schemas on a bounded blocking worker. Only
Codex adds estimated framing; Grok counts the fields directly. The local
`o200k_base` estimate (floor one) sets `X-Llmux-Token-Count: estimate`. Media or malformed counts return
400 without refresh/network. The internal Codex idle probe explicitly builds a **no-cap** body,
not a one-token-budget promise or a client strict-policy request.

The response converter is a state machine over Responses SSE events:
- `response.created` → Anthropic `message_start`;
- text deltas → text blocks; reasoning summary deltas → thinking blocks (summaries, not replay);
- function call items/argument deltas → `tool_use` + `input_json_delta`; stable block identity
  uses upstream `output_index`/`item_id` plus `content_index`, preserving overlapping streams
  and out-of-order item completion rather than assigning every delta to the last block;
- completed output → `message_delta` + `message_stop`; malformed executable arguments on
  normal completion are protocol errors, and incomplete empty arguments are not repaired to `{}`;
- `response.incomplete`, or a completed envelope whose response status is incomplete, maps
  `max_output_tokens` to `stop_reason: max_tokens`, preserving partial text and reported usage;
- other incomplete reasons, `response.failed`, or malformed streams → Anthropic SSE `error`
  (aggregate JSON returns HTTP 502). Truncated tool JSON must not become executable `{}`;
- legitimate provider text/thinking/tool output is preserved, not heuristically scrubbed.
  Reported output usage is not clamped to the request limit or reduced by reasoning tokens to
  make the cap appear satisfied. The existing fresh/cache-read input split is independent.

See [the compatibility reference](../docs/operational-reference.md#codex--grok-compatibility-contract)
for the provider matrix, pinned official sources and 2026-09-11 synthetic endpoint receipts.
A single accepted fixture proves neither all-model support nor reasoning-budget equivalence.

## Control-plane auth

**Web console amendment, 2026-12-16.** [The console](30-web-console.md) terminates
the web session and checks each operation before using the server-held control
credential. Its role file does not affect the data plane. The optional
`webui-login` helper returns provider authorization links and safe outcomes
over a private pipe. It posts the credential to the loopback daemon only
after a fresh authorization check. See [operator setup](../webui/README.md).


Control routes (`/llmux/*`, except `/llmux/models`) require the proxy admin key or
an admin-kind client key even on loopback. Data-plane routes retain keyless local
access. OpenAI Responses and `/v1/models` accept Bearer or `x-api-key` through the
same tenant resolver; malformed/conflicting/unknown explicit credentials never
fall back to keyless access. See `server.rs::client_auth` / `is_control_plane` and
[remote authentication](../docs/remote.md), checked 2026-10-07.

## Key dependencies

tokio, axum (server) + reqwest (upstream/streaming), serde/serde_json, clap, ratatui + crossterm,
tracing + tracing-subscriber, sha2/base64 (PKCE/JWT payload decode), thiserror, ulid, uuid, libc,
rusqlite (`bundled` — the keys-usage store compiles SQLite in, so no build or run host needs a
system libsqlite3 or a matching version).

### Durable keys usage (`key_usage.rs`, keys-history K)

The ONE database in the tree, deliberately scoped: per-tenant request metadata (`ts, tenant,
group, model, status, token counts`) in a single indexed table beside the config
(`~/.config/llmux[-preview]/usage.sqlite3`, `0600` in a `0700` dir; an explicit `$LLMUX_CONFIG`
derives an isolated sibling directory, which is also what keeps tests off the real file).

- **Write path.** The dashboard fold queues a row per `RequestFinished`; `record` is a bounded
  queue push, never disk IO, so no hub or pool lock is ever held across the database. One
  dedicated writer thread drains the queue into batched transactions. A full queue drops and
  counts (observability never applies backpressure); failures increment `errors`/`last_error`.
- **Read path.** `GET /llmux/keys/usage` and the in-process TUI run the SAME bounded
  `GROUP BY tenant, group, model` query on the blocking pool — cost is bounded by the ANSWER, not
  by the history size. Nothing is queried per frame and the document never rides on
  `/llmux/dashboard` (a 90-day answer must not be re-serialized every second).
- **Migration.** `activity.jsonl` stays the source of truth for every other surface. Its prefix is
  imported ONCE into the store, transactionally against a persisted byte offset, with each row
  keyed by the identity it would have been written live under — so restart, overlap with live
  appends, a torn trailing line, and log rotation are all handled without double counting.

## Porting pitfalls now codified

- SSE events fragment across chunks; both passthrough observer and Codex transform buffer correctly.
- Anthropic reset vs Codex reset timestamps differ; parse per source.
- Do not require `content-type: text/event-stream` for Codex 2xx; live backend omits it.
- Never emit `role:"system"` in Codex input.
- Mask credentials in logs; `--log-to` request files are opt-in and capped. Separate
  `raw_io` payload capture defaults to enabled with its own retention/size controls.
- TTY detection: bind/probe happens before TUI init so bind errors never corrupt the terminal.
- Config writes must preserve concurrently refreshed tokens.


## Frontends

A frontend is a client llmux launches plus the ingress protocol it speaks; it is
separate from the backend group that serves a request. Three ship: Claude Code (`llmux run`,
Anthropic Messages on `/v1/messages`), Codex (`llmux run --codex`, OpenAI Responses on
`/v1/responses`) and the Antigravity CLI (`llmux run --agy`, the Google Gemini API on
`/v1beta/models/…`, #316 — the first frontend added as a case of this shape). Each half has
one shared shape, so a further frontend is an added case:

- **Launcher** (`src/cli/run/`). `mod.rs` owns what every client shares: config and
  endpoint resolution, the remote warning or the local `ensure_server_running`, the leading
  `--` strip, the one `GET /llmux/models` fetch (`fetch_catalog`, `CatalogRow`,
  `row_description`), private session files (`SessionFile`: `create_new`, mode 0600,
  removed after the child exits) and `spawn` (child exit code passthrough; a missing binary
  reads `<bin> not found in PATH — install <product> first`). `Frontend { ClaudeCode,
  Codex, Agy }` comes from the run flags (`Frontend::from_run_args`; `--codex` sits in the clap
  `frontend` group) and names the binary and product. Each client's `launch` lives in its
  own module: `claude.rs` (picker `--settings`, `ANTHROPIC_DEFAULT_*_MODEL` exports,
  endpoint env, custom headers), `codex.rs` (session `-c` provider flags, model catalog
  file) and `agy.rs` (the LLM-gateway environment, the starting `--model`; agy discovers
  its models from the daemon, so no catalog fetch). `llmux env` renders its exports
  through the same `Frontend` value.
- **Ingress** (`src/proxy/ingress.rs`). One module answers what a request's client
  protocol needs; `forward.rs` and the `client_auth` gate ask it instead of matching
  Responses paths. `origin(path)` is the `tui::Endpoint` recorded on activity rows.
  `decode` turns the buffered body into the Messages-shaped metadata body (routing,
  metering, activity) plus an optional `NativeInput` (`Responses`, or `GenAi { model,
  method, body }` with the model and method from the URL path — the client body as sent). `error` is the one place that picks the OpenAI, Google or Anthropic error
  envelope; the key registry's denied/suspended/revoked answers keep the Anthropic
  `authentication_error` shape on every path except the Gemini API paths, which answer in
  the Google envelope. `native_group` names the backend that serves the input as it is
  (Responses → Codex, Gemini API → gemini); every other backend gets
  `messages_request(native, served)` and then the native-ingress arms: Claude through the
  Agent SDK, Codex through its translate builder (reached by the Gemini API only, since Codex
  is native on Responses), Grok and Gemini through theirs, anything else through OpenRouter
  at `/v1/messages`. A Messages client takes different paths for the same groups (Claude
  passthrough, the `is_translate` builders). The Gemini API module lives in
  `src/proxy/genai/`; its native gemini answer goes through the transform relay's
  `NativeStream`, which unwraps the Cloud Code frames and reads the usage.
  `adapt` converts the response back at the client boundary, where a native request takes
  its raw-io capture. `accepts_bearer_client_key` tells the auth gate which paths read
  `Authorization: Bearer`.

A new frontend plugs in at both halves: a `Frontend` case, a `launch` module and a flag in
the `frontend` group; an `Endpoint` case in `ingress::origin`, a `NativeInput` variant and
an arm in each ingress function. The compiler points at those arms and at the
native-backend builder in `forward.rs`; it does not point at the sites listed in the
`ingress.rs` module comment (translated-backend arms, the Responses-only checks, the relay's
native-stream handling, the auth gate's key extraction, the count-tokens path test,
`translate_converter`'s body), which a new protocol checks by hand; that comment records
what the Gemini API did at each. The persisted `Endpoint` names (`anthropic`, `open_ai`,
`google`) do not change once shipped.

## Codex frontend

The Responses ingress and Claude Agent SDK transport share the scheduler, leases,
refresh/retry taxonomy and accounting with Messages. The client protocol remains
separate from the backend group. See [feature contract](21-codex-frontend.md) and
[vertical traces](codex-frontend/trace.md). The shipped contract and verified
preview release are recorded in [the convergence loop](codex-frontend/loop.md).

## Claude Code auto-mode routing exception (2026-10-07, generalized 2026-11-12)

Decision record: [27-claude-code-harness-requests.md](27-claude-code-harness-requests.md).

`AppState.auto_classifier_sessions` holds at most 4096 tenant/session entries with a
6-hour TTL; each entry stores the provider serving the session's main model
(`Codex`, `Grok`, or `Claude` for everything else). Recognized main CLI execution
turns always update it, at request entry; the session's warmup (main identity,
`max_tokens: 1`, no tools) seeds an entry only when none exists; subagents and
control turns never touch it. A title for a session with no entry polls the
registry (25 ms, lock released between polls) for up to
`auto_classifier::FIRST_MAIN_WAIT` (3 s) before it is routed. The current JSON-in-string `metadata.user_id`
is normalized to device/session, excluding account UUID. State is not persisted.

On POST `/v1/messages`, with model routing enabled, a recognized security monitor
for a known Codex main session receives a request-owned Codex shape
(`claude_code.auto_classifier_model`, default `luna`, medium, no priority override);
for a Grok main session, a request-owned Grok shape (the configured pin through the
bare `grok` alias, medium). `auto_classifier::Route` carries a `Target` (Codex or Grok
shape) and `forward.rs` builds, meters and converts it on that provider. Original client bytes remain available for raw-io capture;
provider input and activity metadata use the effective shape. An empty/exhausted
Codex group never falls back to Claude for this exception.

The monitor adapter alone can remove a recognized closing-tag stop from provider
input and apply it to a complete, validated verdict. Both client delivery modes
buffer until validation (1 MiB successful-upstream-stream limit; 60-second total
request deadline). Generic Responses control validation and strict-mode checks
remain unchanged. Details and regression receipts are in
[`docs/provider-compatibility.md`](../docs/provider-compatibility.md#claude-code-auto-mode-monitors).

### Internal model mapping and bootstrap context

`internal_requests` recognizes quota, title, notification-status and helper/subagent
wire signatures, reads the Claude tier from the request model, and maps it per main
provider: Codex → `claude_code.gpt_model_mapping` (default `terra`/`terra`/`luna`);
Grok → the pin with effort low for utilities and the client's effort capped at
low/medium/high for Haiku/Sonnet/Opus helpers. The same bounded session registry
selects the provider;
real main execution wins over display-kind heuristics and explicit Claude switches
clear GPT context. Utility routes own their provider shape/response model too, but
only monitors use verdict buffering and the special deadline/size limit. The title
adapter removes only default temperature 1 with diagnostics and maps the captured
schema to Responses `text.format`; generic/strict controls remain unchanged.

`cli::claude_context` conservatively resolves launcher model provenance and merges
a reserved custom header. Only exact startup quota or no-tools title requests may use it when no observed
session exists; it does not seed state. Ingress raw capture retains the original
request; transport strips the reserved header. Existing tenant authorization,
provider pinning, routing-off and count endpoints take precedence. Targets validate
against the central Codex catalog on config load/save/server start; mapping changes
require restart. Real Codex quota headers are relayed without Anthropic fabrication.

Startup context requires `x-llmux-claude-launch-time` (Unix milliseconds) within
120 seconds and not in the future; both reserved headers are stripped upstream.
Expired, missing or invalid timestamps leave unknown sessions unchanged. Remote
clock skew can suppress bootstrap. Session state remains ephemeral: a daemon
restart inside that short window can reuse launch context until a main turn is observed.

## Islands local connection and get-started amendment

The macOS app remains a control-API consumer and never reads provider config. The
[get-started contract](22-islands-get-started.md) adds a narrow CLI-owned handoff
for the local proxy control key: endpoint/port-bound, private process pipes,
executor-only memory, no remote-key reuse. Server authorization stays unchanged.

## Native multi-model agents — ownership boundary (2026-10-08)

The client (Claude Code) owns Agent delegation, tool execution, permissions and
context. Each custom agent's request arrives at llmux as an ordinary Messages
request whose `model` is the agent's `model:` id; llmux resolves the backend group
per request (`resolve_group` in `src/proxy/forward.rs`) and the scheduler picks an
account within that group. llmux has no consensus, review-round or "trinity"
feature; those are the project's agent files and prompts.

```text
Claude Code (parent, claude-fable-5-1[1m])
  ├─ Agent gpt-reviewer   model: gpt-6-astra[1m] ─┐
  ├─ Agent grok-reviewer  model: grok-4.7        ─┤  POST /v1/messages (x per agent turn)
  └─ own turns            model: claude-*       ─┤
                                                  ▼
                               llmux :3456  resolve_group(model) → scheduler(group)
                                   ├─ claude group → Claude account (native Messages)
                                   ├─ codex  group → Codex account  (Messages→Responses→Messages)
                                   └─ grok   group → Grok account   (Messages→Grok Responses→Messages)
```

Evidence: measured 2026-10-08 on preview 2026-10-08-0306 — activity rows
`kind=subagent model=gpt-6-astra group=codex status=200` and
`kind=subagent model=grok-4.7 group=grok status=200` alongside parent rows in group
`claude` (command, transcript excerpt and selected rows are reproduced in the user guide `docs/multi-model-agents.md`; the full activity log is kept outside this repository).
