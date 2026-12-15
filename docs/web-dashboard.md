# Web dashboard

An admin-only web page for one llmux daemon, at `https://llmux.<your domain>/`. It answers four questions
about the people who share the daemon: who is doing what right now, who uses how much, what happened in
one session, and what exactly went over the wire.

It runs from `webui/` beside the daemon and signs in through the host's soma-work dashboard: one login
opens both. Only soma-work admins (`ADMIN_USERS`) get in.

## What you see

**세션 (sessions).** One card per Claude Code, Codex or soma-work conversation that went through llmux.

Every model name on the page has its provider's mark on the left: Anthropic (Claude models), OpenAI (gpt, codex and
the `sol` / `terra` / `luna` / `astra` aliases), xAI (grok) and Google (gemini, `argon`, `neon`, `carbon`, `hydrogen`). An OpenRouter model shows its
maker's mark, and a model of an unknown maker shows a plain chip. The marks appear on session cards, the session
detail (model, context window, conversation answers, requests), the raw viewer, the users view and the activity
table.

- Columns: 응답 필요 (waiting for a person), 실행 중 (running), 완료 (done, by day).
- The name pill on each card is the person whose issued key sent its requests. The chips above the board
  filter by person. The number on a chip is how many of their sessions are running.
- 출처 (origin): `soma-work` (a soma-work task on this host), `개인 PC` (Claude Code on someone's own
  computer with their key) or `이 머신` (a console on this host).
- 주의 (attention) lists live sessions that cross a threshold:
  - more than $25 in the last hour;
  - more than 150 requests in 10 minutes;
  - 3 or more errors or aborts in 30 minutes;
  - a tool call waiting more than 10 minutes;
  - more than 3 hours since the last instruction;
  - context window 80% or more full.
- Side calls are hidden by default and counted on the line under the chips ("부속 호출 N건 숨김"). These are
  safety reviews, card titles, summaries and next-prompt suggestions: automatic calls of 1–3 requests that
  are not work a person did.

**세션 상세 (session detail).** Open a card to see its detail.

- 개요 (overview): cost, requests, tokens, instructions, tool calls, duration and errors.
  - Each instruction the person gave, with the tools it used, the files it changed, the number of
    requests, its cost and how it ended.
  - The files changed, PR and issue links, and how full the context window is.
  - Where it ran: folder, branch, Claude Code version, OS, MCP servers and the subscription accounts used.
- 작업 로그 (work log): one group per instruction, each with its tool calls (arguments and results).
- 대화 (conversation): the chat.
- Claude Code 화면 (Claude Code screen): the session drawn the way the Claude Code terminal draws it:
  - the welcome box, `>` prompts, `⏺` text and tool lines (green when the tool succeeded, red on error);
  - `⎿` results with `… +N lines`, `Update(file)` with its diff, `Update Todos`, `✻ Thinking…`;
  - the input box and status line at the bottom.
  Click a tool line to expand its full result; times are in the hover title.
- 요청 (requests): the session's llmux requests, newest first. The next older page loads by itself as you
  scroll to the end of the list (25 to 200 at a time; filter by kind). A running session's new requests are
  added on top without moving what you are reading. A session keeps its newest 4,000 requests; the end of
  the list says so when older ones were let go. Open one to see the raw record.
- Raw viewer: the web twin of the TUI raw viewer.
  - Legs: `Request`, `Upstream Req`, `Upstream Resp` and `Response`. The upstream pair appears only on translated
    exchanges.
  - Each leg shows the general block, headers and body.
  - The body opens as a JSON tree with only the last message expanded. An SSE response is shown as the assembled
    message plus its events. Expand any node; long strings open in full.
  - 원문 shows the bytes as captured, and 원문(정렬) shows them pretty-printed.
  - 복사 copies the body, curl 복사 copies a replayable command, 전체 복사 copies all legs, and 기록 저장
    downloads the record JSON. Credential header values stay `•••redacted`.
- 에이전트 (agents): subagents, when the transcript is on this host.

For a session run on someone else's computer there is no transcript on the host. The detail is rebuilt
from the newest raw-io request of that session, so raw-io capture must be on (`raw_io.enabled`) for these
sessions.

**사용자 (users).** One row per issued key.

- Each row shows cost, requests and errors for the chosen window (1h, 24h, 7d or 30d). These are the
  daemon's exact numbers (`/llmux/keys/usage`).
- It also shows what the person has running or waiting now, where today's sessions ran, and an estimated
  24-hour spend curve.
- Open a row to see that person's live and recent sessions, models and the accounts they used.
- `이전 키 사용 중` on a row means a client on the daemon's machine sent the secret the key had before a rotation in the
  last 24 hours. For 7 days after the rotation those requests are counted in this row; hover (or open the row) for how
  many (since the daemon started) and when the last one came, then give that client the new key. The flag goes away
  24 hours after the last such request.
- `키 없음 · 이 머신` is traffic sent from the daemon's own machine without a key: local consoles and soma-work's own
  automation.

**활동 (activity)** and **계정 (accounts)** show the same data as the TUI. Account and key changes are made
in the TUI or with `llmux keys`; the web page is read-only.
On 계정 a benched account names its cause and fix (`Login expired 400 · sign in again`), and an account whose
Claude login ends within 5 days says so (`Ready · login ends in 7h 59m · sign in again`) — the same verdicts as
`llmux status` ([operational reference](operational-reference.md#login-expiry)).
Its `plan` and `type` columns name each account's plan (`max20`, `max5`, `pro`, `team`, `promax`, …) and whether it is a
personal subscription (`Personal`) or a seat in a team (`Team`, in the accent color); hovering the plan shows the
upstream values it was read from (`org claude_team · tier default_claude_max_5x · …`). `?` means the daemon has not
read the plan yet, `-` a provider without plans. The data is the daemon's own (`plan` on `/llmux/dashboard`), so an
older daemon shows `?` under `type` ([operational reference](operational-reference.md#usage-controls-refresh--resets)).

**On a phone.** Every control is a 44px target and every field is 16px text, so iOS does not zoom in when you
type. The search takes its own line. The 계정 table and the 활동 log scroll sideways inside their panel; the page
itself does not. Status words (`Serving`, `Ready · login ends in …`, errors) meet 4.5:1 contrast in both themes.

## Numbers

- Window usage on 사용자 comes from the daemon and is exact.
- Session and hourly costs use each request's daemon price, including a known zero. The daemon
  replays the original `activity.jsonl` quote even if an override has changed. Restarting the web
  server after that request leaves the live list therefore shows the same quote. A dashboard
  update replaces a quote only for the same tenant, request ID and exact finish millisecond
  (`at_ms` on the dashboard, `ts_ms` in history). IDs reused after restart count separately.
  A missing rate on a fully measured request (`priced: false`, zero and no sub-inferences) removes a stale quote
  and restores the estimate. Session detail refreshes when the quote becomes complete or a
  newly learned rate changes the session estimate.
- A dispatched inference without usage has an incomplete quote, unlike a provider reporting
  both zero counters at a known rate. Local answers and native Claude token-count requests
  cost zero. They count as requests but not as measured usage or inference-average samples.
  If only one side was reported, `tokens.missing.input` or `tokens.missing.output` marks
  the gap. Keep the measured side and its subtotal, even when it costs zero. Activity and
  chat show `+?` on positive subtotals and `—` instead of an unknown price.
- `priced: false` means the price is incomplete. The session and hour keep the known `cost_usd`
  subtotal, marked **일부 비용 미포함**
  (some costs excluded). The daemon does not identify which sub-inferences it priced, so the
  dashboard never adds estimates to that subtotal, even when the known components were free.
  Older rows without a quote and single-component requests with no known charge are estimated
  from their own counters, never from their share of the hour's request count. These are
  API-equivalent estimates (`≈`), not subscription charges.
- A partial hour or day with `rate_known: true` still gives a rate for its measured
  counters. For example, $8 for two million known input tokens can price an older
  million-token input at $4 even when the other request omitted its output. It tells us
  nothing about the output rate. If rates cannot be solved, only complete model rows
  supply per-request averages. Exclude `non_inference_requests` and sub-inference charges from
  that calculation. Never apply an average to a sub-inference. An unresolved component
  contributes no dollars and marks the estimate incomplete, unlike a known zero rate.
  A daemon price already includes advisor calls, compactions and billed fallback attempts;
  otherwise each is estimated separately at its own model and class. The solved rates include the
  extended-TTL cache-write rate (Claude 1h, OpenAI 12h) next to the short-TTL one, and the per-search
  web-search fee, so history rows that report them price like the daemon's (2026-11-11, #278). A model
  whose recent writes were all one TTL takes that TTL's rate for the other.
  A history row is priced in its own price class (long context, Fast, dated rates): the solver fits
  each class on the `price_classes` parts the daemon prices separately, and the standard rates on the
  rest of each row. A class with no solved rate falls back to the model's standard rates, which
  understates it; an unbilled refusal costs nothing (2026-11-12, #278, #283).
- Context fill uses the latest successful main response with complete, nonzero usage (`user`, `sdk` or
  `other`, including tool continuations). Failed or aborted calls, subagents, recaps and compactions
  do not replace it. A partial measurement still counts toward session totals but cannot
  replace a complete context reading. Legacy rows without a gap marker remain readable.
  Fresh input + cache reads + cache writes + output count once; extended writes
  are a subset. Unlike session totals, this excludes earlier turns and sub-inferences.
  The denominator is the selected `/llmux/models` row, not an auto-compaction threshold.
  While the first main request is running, its protocol supplies the client label and icon,
  not a context measurement. Completed main turns take precedence over in-flight requests.
  `/v1/responses` alone does not identify a Codex picker session. When present, the validated
  `codex_context_window` on the activity row takes precedence over the catalog, including on
  replay after the catalog changes. It reflects local cache limits and supported
  [launcher overrides](models.md#codex-model-picker). A zero hint means the override could not
  be resolved and the meter is hidden. For example,
  500k of a 600k extended Astra picker row is 83% and triggers the warning. A raw SDK call
  to the same endpoint uses public `max_context`: 750k of the 1M row is 75%. Older history,
  custom catalogs and launches without the picker also use the public row when no hint is present.
  Managed Codex 0.177.4 sends `thread-id` without `metadata.user_id`. For these turns, llmux
  derives a tenant-scoped `codex_session_id` from the thread UUID. Dashboard cards and detail
  links use `c-<uuid>` for these threads so a client-supplied session ID or label cannot join
  them. In-flight rows, completed requests and history use the same display key. It is never
  billed or sent upstream. Cache keys never identify a conversation. Without
  either session signal the request counts toward usage but has no conversation card.
  For example, 300k on Grok 4.7 is 60%, including its `-build` and `-build-fast` names.
  Unknown capacity or no measurement hides the percentage. Usage above the catalog window can
  exceed 100%. Activity and history may carry `context_model` for lookup only; `model` still
  groups usage. Without that hint (older logs or a client that stripped `[1m]`), only the
  recorded id or alias is available. See [FAQ](faq.md#why-does-the-dashboard-show-60-when-claude-code-shows-more-room).

## Run it

See [`webui/README.md`](../webui/README.md) for settings. A host that already serves soma-work at
`agents.<domain>` needs three things:

1. The LaunchAgent from `webui/deploy/ai.2lab.llmux-webui.plist.example`. It binds `127.0.0.1:4780` and sets
   `AUTH=soma`, `SSO_ORIGIN`, `PUBLIC_ORIGIN` and `COOKIE_DOMAIN`.
2. The two Caddy sites from `webui/deploy/Caddyfile.example`. They add the `/__llmux/*` bridge, the return
   after login and the shared logout on `agents.<domain>`, and add `llmux.<domain>` itself.
3. A certificate and DNS record for `llmux.<domain>`.

How the login works:

1. The bridge reads the soma-work session cookie.
2. It checks `/auth/me` for `isAdmin`.
3. It copies the same token into `llmux_sso`, scoped to the parent domain.

Logging out of soma-work clears `llmux_sso` too. Because the cookie is scoped to the parent domain, every
`*.<domain>` site on that host receives it. It is `HttpOnly` and `Secure`.
