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
    forward/           # the steps of a request, see "Attempts of one request"
      arrival.rs       # its body, and the model when that is not the one it names
      limits.rs        # 429s: what is waited out, who is parked, when it is given up
      lease.rs         # who serves, is the login good, what an answer says about the account
      outgoing.rs      # one place per backend that shapes its request, and the sending
      relay.rs         # the way back: verbatim or converted, one end for every stream
      convert.rs       # which stream converter an answer gets
    forward.rs         # request rewrite, provider dispatch, retry taxonomy, refresh choke point
    refresh.rs         # token refresh jobs: shared per credential, outlive the request, retry waits
    ingress.rs         # client protocol per request: origin, decode, error envelope, native backend, return adapt
    auto_classifier.rs # bounded main-session context + monitor verdict adapter
    internal_requests.rs # scoped utility/subagent signatures and alias mapping
    responses.rs       # OpenAI ingress validation, transcript/tool conversion, SSE/JSON output
    sse.rs             # passthrough + transform relay; SseTransform trait
    logging.rs         # optional request logs, credential masking
    raw_io.rs raw_store.rs # both sides of an exchange (`Exchange`), and where they are kept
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

### Which code serves whom

Five backends, three client protocols. "Translated" always means into one Messages body,
so a backend has one place that shapes a request for it (`Outgoing::shape`).

| Backend | Messages client | Responses client | Gemini API client |
|---|---|---|---|
| Claude | as it is (`Provider`) | translated, sent by the Agent SDK | the same |
| OpenRouter | as it is, another `model` (`Provider`) | translated, then as on the left | the same |
| Codex | `responses_request` up, `responses` back | as it is | translated, then as in Messages |
| Grok | the same two, `ResponsesFlavor::Grok` | translated, then as on the left | the same |
| Gemini | its own builder and converter; not for Claude Code | translated, then as on the left | as it is, in the Cloud Code envelope |

The `Provider` trait is the seam of the backends that take Messages as they are, and only
of those (decision A of #103, 2026-12-29). The others speak another protocol and stream
through a converter, so the trait's hooks on a whole body do not fit them. They are picked
by a match on the backend group in `Outgoing::shape` and `convert::translate_converter`. A
new group does not compile until the first of them names it.

Besides the daemon, the same binary is a client of a remote one
([remote CLI](13-remote-cli.md)). `GET /llmux/models` is the catalog every launcher and
picker reads ([`catalog.rs`](../src/catalog.rs), [models](../docs/models.md)).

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

## Attempts of one request

`run_taxonomy_loop` (`forward.rs`) repeats an attempt until one has an answer for the
client. One attempt goes through these steps, each in the module that owns it:

| Step | Where | Ends the request with |
|---|---|---|
| 1. Lease an account of the first lane that can serve | `acquire_walk`, `limits::no_lease`, `lease::misrouted` | 429 or 502, nobody can serve |
| 2. Can the backend carry the request? | `compatibility_gate`, `outgoing::messages_of` | 400, or the local token count |
| 3. Is the login good? | `lease::ready` | 502, no OAuth client or no Cloud Code project |
| 4. Does the backend have this endpoint? | the loop | 501, or the local token count |
| 5. Shape the request for the backend and send it | `Outgoing::build`, `Outgoing::send` | 400 or 502, not built; 502, no answer |
| 6. Give the limit headers to the scheduler | `reevaluate_if_current_ineligible` | |
| 7. Read the status | `classify`, then the tables below | the answer, relayed |

Steps 1 to 3 come before any upstream call: a request that cannot be served costs no
token grant and no quota.

What one attempt leaves for the next, and what bounds it:

| State | Owner | Grows with | Bound |
|---|---|---|---|
| `switches` | `limits::Tries` | an account left behind | one per account of the pool, none for a quota ping |
| `same_account_waits` | `limits::Tries` | a short `retry-after` waited out | 2 |
| `parked` | `limits::Tries` | a wait for a cooldown (3 s at most), a pause after a burst (8.05 s) | 20 s together |
| `swept` | `limits::Tries` | an account that answered 429 without a time | the candidates of the walk |
| `force_refreshed` | the loop | a forced refresh after a 401 | one per account |

What happens next. "Next account" counts as a switch; when none is left the client gets
the answer in brackets.

| Signal | When | The account | Next |
|---|---|---|---|
| nobody to lease | a quota window is used up, or an upstream named the wait | | 429 with the soonest reset |
| | all are cooling down, the first for 3 s at most, time left | | wait, new attempt |
| | the same, but longer, no time left, or a quota ping | | 502 |
| 429 with a wait of 5 s at most | first or second time | free, not parked | wait, same account |
| 429 with a wait | longer, or the third time | parked that long | next account (429, the lane's soonest reset) |
| 429 without one | somebody was not asked yet | cools down 8 s, for a Fable request in the Fable scope only | next account (502) |
| | all were asked and the walk is locked out, time left | the same | pause, `switches` starts over |
| | the same, no time left | the same | 502 |
| login expires in 5 min | refreshed | new token | go on |
| | another login is in the pool by now | | lease again (502) |
| | the refresh token is dead | benched with the cause | next account (502) |
| | refresh failed for now, or no OAuth client and the token is still good | | go on with the old token |
| 401 | first for this account, a token | one forced refresh | same request again |
| | that refresh failed for now | login kept | 502 |
| | the refresh is dead, a second 401, or a key | benched with the cause | next account (502) |
| 5xx, or no answer | | no verdict | 502 and `Connection: close`: the client sends it again |
| the SDK's verdict on the account | | benched | next account (502) |
| anything else | | | relayed |

Grok and Gemini name a wait in the body (`limits::wait_in_body`); it counts like a
`retry-after`. A 502 means "send it again" and never carries a long wait; a 429 always
says how long.

An answer goes back through `relay` (its own bytes) or `relay_translate` (a converter in
between). They stay two functions; what they share is the end. `RelayCapture::finish`
counts the usage, stores the raw record, writes the request log, publishes the row and
lets go of the account, in this order, for every stream. A native ingress converts once
more, so its raw record and its row wait for `ingress::adapt`. Whatever else ends a
request (an answer in one piece, an error, a client that leaves before there is one) ends
it in `ForwardContext::end`: it writes the request log, and the row if nothing has yet.

A converted answer is whole with its last event, as it is for the Codex CLI. The client
goes on and the account is free then. The rest of the connection is read in the
background, for a second at most, so that it can be used again; that it breaks or never
ends is no failure. One that breaks before the last event is an error event in a stream,
and a 502 where the client waits for one piece. Gemini names no last event (counts can
follow the finished answer), so there the end of the connection is the end. When the
client leaves before the last event, the connection is dropped at once, also while the
model thinks and has no word for the client.

### What holds it

Every rule on this page was broken on purpose, one at a time, and at least one test
failed for each (2026-12-29, 141 rules in `src/proxy/forward/`, `forward.rs`, `sse.rs`,
`raw_io.rs`, `ingress.rs`, `threads.rs` and the scheduler). The contracts a change here
must not break, with their tests in `src/proxy/forward.rs`, or where it says so in
`tests/e2e.rs` and `tests/e2e/` (e2e), `src/proxy/sse.rs` (sse), `src/scheduler/mod.rs`
(scheduler) and `src/scheduler/select.rs` (select):

| Contract | Tests that fail without it |
|---|---|
| A passed-through stream reaches the client byte for byte | `sse_stream_is_byte_identical_and_usage_recorded`, `sse_stream_passes_through_byte_identical_under_fragmentation` (e2e) |
| The account is leased until the last byte and free after it | `every_wire_ends_with_one_row_one_log_and_one_record`, `idle_upstream_stall_aborts_stream_and_releases_lease` (e2e), `responses_disconnect_releases_lease_without_waiting_for_idle_timeout` (e2e) |
| An account is never switched in the middle of an answer | `threshold_crossing_switches_next_request_but_not_in_flight` (e2e), `switch_to_does_not_cancel_in_flight_leases` (scheduler) |
| One row, one request log and one raw record per request, whatever the client speaks | `every_wire_ends_with_one_row_one_log_and_one_record`, `a_stream_that_breaks_off_is_a_failure_with_a_reason`, `a_dropped_request_ends_once_and_a_panic_ends_it_as_an_error`, `a_refusal_of_llmux_is_not_on_record_as_the_upstreams` |
| An answer is whole with its last event: nobody waits for what the connection does later, and a break before it is a failure | `a_whole_answer_outlives_its_connection` (e2e), `what_follows_an_answer_is_read_without_the_client` (sse), `a_finished_gemini_answer_outlives_its_connection` (e2e), `translated_tool_bytes_need_confirmation_even_on_a_reset` (sse), `codex_failed_non_streaming_request_books_its_reported_usage` (e2e) |
| A client that leaves in the middle of an answer cancels it at the provider | `an_answer_that_nobody_waits_for_is_cancelled` (sse), `a_client_that_leaves_ends_its_row_and_fails_nobody`, `responses_disconnect_releases_lease_without_waiting_for_idle_timeout` (e2e) |
| A conversation goes on from a whole answer with a good status, also when the connection broke behind it, and from no other | `a_claude_conversation_sends_only_its_new_messages` (e2e), `a_turn_that_failed_is_continued_by_the_next_attempt` (e2e), `answers_that_must_not_be_continued_are_not_remembered` (`src/proxy/threads_tests.rs`) |
| A raw record has the provider's headers next to the provider's own bytes and nowhere else, and there is none once the store is switched off, also for answers already on their way | `a_record_has_the_upstreams_headers_only_next_to_its_bytes` (e2e), `an_error_of_llmux_is_not_on_record_as_the_upstreams_answer` (e2e), `the_raw_switch_counts_when_the_answer_is_there`, `what_went_upstream_is_there_when_the_raw_store_is_switched_on` |
| Waits in a request end after 20 s | `waits_for_a_cooldown_end_with_the_budget`, `non_fable_429_sweep_exhausts_park_budget_then_transient_502` |
| A burst over every account is waited out, not hammered, and then served | `a_burst_across_lanes_sweeps_every_lane_then_paces`, `concurrent_non_fable_429_bursts_stay_within_aggregate_attempt_cap`, `fable_429_burst_rides_out_consecutive_grace_parks_to_200` |
| A short wait stays with the account, twice, and frees it meanwhile | `short_429_waits_and_retries_same_account`, `the_third_short_429_in_a_row_moves_to_another_account`, `an_account_is_free_while_a_request_waits_out_its_429` |
| A named wait parks the account that long and is told to the client | `long_429_parks_account_and_switches_to_next`, `exhausted_pool_returns_429_with_soonest_reset`, `grok_429_free_usage_exhausted_parks_a_day` (e2e) |
| One forced refresh per 401; a dead login is benched with its cause | `first_401_forces_refresh_and_retries_same_account`, `second_401_marks_auth_failed_and_switches`, `auth_failure_status_survives_refresh_gateway` |
| A request the backend cannot carry costs no refresh and no call | `grok_reports_real_losses_and_rejects_before_refresh` (e2e), `gemini_strict_mode_refuses_a_lossy_request_without_upstream` (e2e) |
| A switch is committed only from the account the decision saw | `commit_switch_cas_aborts_on_changed_current` (scheduler) |
| The current account stays unless another is clearly better | `stays_on_eligible_current_within_switch_margin` (select), `proactively_switches_off_eligible_current_for_clearly_more_perishable` (select) |

What they cannot show:

- *Low.* The loop asks `lease::misrouted` about every lease. The scheduler never hands out
  a wrong one, so no test can reach that line; the check itself has a test.
- *Low.* A provider that changes its protocol. The mock servers answer with recorded and
  hand-written streams. A live check belongs to every model update.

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
  unknown/unsupported blocks, malformed tool structures and nameless tools with field
  paths (no payload contents) in `InvalidRequest`, rather than dropping them;
- turns Anthropic's `web_search_*` tool into the backend's own search, and the searches in the
  answer back into `server_tool_use` and `web_search_tool_result`. Other tools that only
  Anthropic's servers run are left out and reported as `server_tools`;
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
- sends `stream: true`, `store: false` and the resolved model and effort, asks for the encrypted
  reasoning, and names the shared tool or instruction prefix in `prompt_cache_key`, so that
  requests with one prefix reach the server that has it in its cache.

Where the two backends differ. Everything else is the same code; what a user notices is in
[provider compatibility](../docs/provider-compatibility.md).

| | Codex | Grok | Where |
|---|---|---|---|
| Model | known ids as they are, aliases to the newest of their kind, else the pin | any `grok-…` as it is, else the pin | `resolve_upstream_model` of each adapter |
| Effort | the configured one wins; `max` and `ultra` go up as `max` from 5.6 on, else as `xhigh`; `persistent` on 6.3 | the configured one wins; clamped to the model's own list; no field for `none` or an unlisted model | `resolve_reasoning_effort` of each |
| Speed | `service_tier: "priority"` when `codex.fast` | none | `RequestPlan::priority_tier` |
| Reasoning of earlier turns | `context: "all_turns"` from 5.6 on | nothing to ask for | `codex.rs::translate_request_at` |
| Verbosity | `low`, as the Codex client sends | not sent | the same |
| Web search | asks for the pages it found | sends them unasked; its name for blocked domains is `excluded_domains` | `responses_request.rs::hosted_search`, `build_responses_body` |
| Cache key | also as the header `session-id` | in the body only | `codex.rs::wire_request` |
| `max_tokens` | left out and reported | `max_output_tokens`, with a warning | `responses_request.rs::convert` |
| Images | PNG, JPEG, WebP, GIF | GIF goes up as PNG | `passthrough_media_types`, `converted_media_types` |
| Audio | user messages | refused | `audio_data_url` |
| Tools loaded by a search | added to the input where they were found | added to the tool list | `responses_request.rs::convert` |
| Token estimate | with Codex's framing | text only | `Prompt::estimate` |
| Headers | account id, `originator`, beta flag | the CLI's identity, only at its own proxy | `wire_request`, `grok.rs::build_request_with_shape` |
| Native ingress | Responses goes up as it came | through Messages | `ingress::native_group` |

Checked 2026-12-29 (#102): the differences are configuration of the shared core or facts
about the backend. Nothing is left in two copies that a common function could hold.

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
  (Responses → Codex, Gemini API → gemini); every other backend gets the Messages body of
  `messages_request(native, served)` and serves it like a Messages client's, except Claude,
  which goes through the Agent SDK ([which code serves whom](#which-code-serves-whom)). The
  Gemini API module lives in
  `src/proxy/genai/`; its native gemini answer goes through the transform relay's
  `NativeStream`, which unwraps the Cloud Code frames and reads the usage.
  `adapt` converts the response back at the client boundary, where a native request takes
  its raw-io capture. `accepts_bearer_client_key` tells the auth gate which paths read
  `Authorization: Bearer`.

A new frontend plugs in at both halves: a `Frontend` case, a `launch` module and a flag in
the `frontend` group; an `Endpoint` case in `ingress::origin`, a `NativeInput` variant and
an arm in each ingress function. The compiler points at those arms and at
`native_request` in `forward/outgoing.rs`; it does not point at the sites listed in the
`ingress.rs` module comment (the Responses-only checks, the relay's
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
