# Web console

Follow your team's tasks, lend a subscription and check whether a setting
took effect. The console runs from source beside the shared daemon.
See [installation and SSO](../webui/README.md).

Administrators and account managers open the account dashboard at `/`
or `/accounts`. Use **계정 → 구독 계정** to manage a subscription. The logo
returns to the first page allowed for your role. Members start on the team
board and receive no subscription data.

## Roles

Sign in through the configured dashboard. The account menu shows your current
web role. An unlisted identity cannot enter a pinned installation.

| Web role | What you can do |
|---|---|
| 일반 멤버 · Member | See the whole team's task list with public task numbers, owner aliases, status, source, times and counts. |
| 계정 관리자 · Account manager | Also connect, pause, resume, remove and assign subscriptions, and edit a user's ordered pools. See subscription names, quotas and the client key IDs, names and email addresses needed for assignment. |
| 관리자 · Administrator | Also read task contents, requests, usage, logs and account diagnostics. Manage provider API keys, limits, manual selection, reset credits, pool definitions, global settings and web grants. |

Only administrators receive conversation titles, instructions, device details,
paths, tool results and request bodies. A member or account manager cannot
open a private task URL, even for their own work. A verified Google viewer
may see **나** next to an owner alias when the address matches an unrevoked
client key. This hint grants no additional access.

To delegate, open **설정 → 웹 접근 권한** (`/access`), select **권한 추가**, enter
the sign-in email, choose a role and review its scope before confirming.
Email-only grants require verified Google sign-in. No invitation is sent.
For Slack or Microsoft, have the operator bind the verified issuer subject
in the [private access file](../webui/README.md#access-file). Only the operator
can configure administrators. Change a role or select **회수** to revoke it.
Current grants are checked again on requests, including existing sessions.

Web roles, [client keys](operational-reference.md#multi-tenant-client-keys)
and subscription assignment are independent. A web grant issues no key.
Removing a grant leaves CLI access and pool routing unchanged. Review them
separately when a user leaves.

## Delegate one API key

1. Open **설정 → API 키 권한** (`/keys`) as an administrator. Search for
   the name, email or key ID. Verify the ID when a user has several devices.
2. Choose **권한 변경 → 계정 관리자** and confirm. Only that key gets
   subscription management. Every device using that key gets the same scope.
   The console shows the saved role after checking it with the daemon.
3. Open **다른 Mac에서 연결** for the host and port to use in
   [Islands](llmux-islands.md#remote-daemon). Use the secret saved at issue
   time. The key editor never shows or resets it.
4. Select **모델 호출** to withdraw management and retain inference.
   Suspend or revoke the key separately to stop new requests altogether.

A web invitation, the API key grant, and a subscription assignment are
independent. A delegated key can manage the server's subscriptions and
user pool assignments. It cannot grant access or read individual requests.
The administrator key type is managed separately by the CLI.

## Follow team tasks

**작업** (`/tasks`) opens the kanban board grouped by 실행 중, 대기 중 and 지난 작업.
Choose **목록** for the compact list (`/tasks?layout=list`). Existing task links
at the root still open the board or the requested session. Filter by status, owner or source and sort by recency or request
count. A name under **담당자** shows how many of that person's tasks are running,
such as `dan · 실행 2`. The 30-minute summary groups tasks by their last activity. Search terms
stay in the tab. Back returns to your filters after inspecting a task.

Administrators can search titles, folders and instructions, sort by tokens,
and distinguish a personal computer from the daemon host. Model marks identify
Anthropic, OpenAI, xAI and Google models, including aliases. OpenRouter models
use their maker's mark when known. The owner comes from the client key that
sent the request. Automatic side calls such as safety checks, titles,
summaries and suggestions are folded by default. Use the checkbox under the
list to include them.

Administrators see flags on board cards and list rows for at least $25 in an
hour, 150 requests in ten minutes, three errors or aborts in 30 minutes, more
than three hours since the last instruction on a running task, or a context
window at least 80% full. A tool waiting ten minutes shows as the status
**도구 대기**. The board marks the edge of a flagged card while its task is
running or waiting. **주의** beside the status filters counts these tasks and
shows only them, on the board and in the list (`/tasks?status=attention`). It
is hidden at zero unless selected. A past task can keep a flag but is not counted.
Members and account managers receive no flags, so no cost reaches them this way.

## Connect a subscription

Select **계정 → 구독 추가**, then select a service. Sign in and approve
only the request you just started. If the pop-up is blocked, choose
**로그인 창 열기**. If the script cannot open a window, this action uses a standard browser link.
Keep the accounts tab open. A shared WebUI with the
[server helper](../webui/README.md#provider-sign-in-without-a-host-desktop)
handles the sign-in methods below. Codex, Grok and Gemini connect by themselves
after you approve. Claude needs one more step: you paste a one-time code.

- **ChatGPT · Codex** and **Grok** use device approval. Enter the displayed
  code on the provider's page if prompted. ChatGPT may require enabling
  device code authentication in its security settings. After approval the
  console requests that the provider window close and focuses the connected
  account. If the browser isolates the popup, it may stay open even after the
  server has saved the subscription. Check the roster before signing in again.
- **Google · Gemini** returns to the dashboard after consent. Configure the
  server-side OAuth client and register the web redirect. The menu indicates
  when credentials are missing. Read the [provider terms and account suspension risk](configuration.md#gemini-accounts)
  before starting.
- **Claude** is connected by hand with a one-time code. Find it under **수동 연결**.
  1. Select **Claude 로그인** and approve in the window that opens.
  2. Claude shows a one-time code on its own page. Copy the whole code.
  3. Paste it into **Claude 일회용 코드** in the dashboard. Paste it in one go,
     because the field clears after every change. The account is then connected.

  The dashboard accepts only the code from the login you just started. It never
  reads your clipboard. The Claude window stays open, so close it yourself.
  Automatic return is not available for Claude, because the provider rejected
  the hosted return address on 2026-12-18. Local and native Claude login are
  unchanged. See the [verification scope](../webui/README.md#approval-and-automatic-return).

The original session has five minutes for approval. For Claude, paste the code
within the same five minutes. A validated return or code near
the deadline has bounded time to finish exchange and registration. Cancel an
abandoned attempt. The dashboard checks your access again and refreshes the roster
before displaying the connected account. The sign-in sheet closes
automatically. If a filter hid the row, the console clears the filter.
Choose **풀 배정** on the confirmation banner to change the assignment.
**New subscriptions begin in shared** and may be selected immediately.
If completion is uncertain, reload the roster before trying again.

In the shared browser flow, signing in again with the same provider and
account ID keeps the existing name. An older daemon may display a new
subscription with a random suffix after `~` to avoid a name collision.
An updated daemon rejects a conflicting name for a different identity
(HTTP 409). Check the roster before trying again.

SSO account managers need the helper to start sign-in. Without it, an
administrator can use the daemon's login flow, which may require access to
its desktop. Administrators can also add an Anthropic API key under a
distinct name or authorize OpenRouter, which issues an API key. The console
checks access immediately before the exchange and again before registration.
If disconnected during that exchange, check OpenRouter for a newly issued,
unused key before retrying. Revoke that unused key at the provider and
resolve any reported account conflict or pending provider setting first.

For an Anthropic API key, choose an unused name up to 489 characters.
The console reserves a trailing `~` and 22 letters, digits, underscores or
hyphens. Older daemons append this random suffix to the saved name. The
roster shortens it for display. Open the account to check its full name
before changing its settings or removing it.

## Assign capacity

In **계정**, check the provider, state, weekly quota, reset and current pool.
The display menu sets remaining or used quota, reset countdown or UTC time,
sort order, compact rows and whether to hide exhausted accounts in this tab.

- Open a subscription and select **풀 배정**. Search by user, key ID or pool.
  Choose shared, a dedicated client key or a named pool. Check the target
  and end time before applying, then verify the refreshed row.
- For a temporary loan, choose a local end time or one hour before the weekly
  reset. The latter may await the first usage reading. On expiry the account
  returns to shared **paused**. Resume it explicitly when ready.
- **사용자별 풀** controls the order for one key. Its dedicated subscriptions
  come first, then ordered named pools, then shared. Inherit the common order,
  supply a custom order, or select no extra pools to skip named pools.
  Administrators manage the common order, named pools and scheduler overrides.
  Updated daemons reject concurrent creation of the same pool with HTTP 409.
  On earlier daemons, avoid creating the same pool simultaneously in another
  console or the CLI. The last request can replace its scheduling mode.
  A change to the account type during pause, removal or assignment requires
  a fresh selection. Only updated daemons can check the type at save time.
  See [subscription pools](operational-reference.md#subscription-pools).
- Pause to stop new selections. Removing a connection also removes its pool
  assignment and account limits. Provider billing continues.

Administrators see plan and seat labels (팀 or 개인) when known. Account
details show login expiry and authentication history. Select **다시 로그인**
to renew an expired login. Use **지금 사용** to prefer an eligible account in
its provider and pool for up to five minutes. An account's weekly and Fable
limits are saved together. Blank inherits the default and zero sets a zero
ceiling. **사용량 갱신** reads upstream quota and reports partial failures.
**리셋 크레딧** spends a real entitlement after confirmation. If the result
is uncertain, use the pending retry with the same request ID. Starting a
fresh redemption could spend another credit. See [usage controls](operational-reference.md#usage-controls-refresh--resets).

## Administrator settings

Open **설정** (`/settings`), search for an option and review changes before
saving. The groups cover the [settings of the terminal dashboard](operational-reference.md#settings).

| Applies | Controls |
|---|---|
| 즉시 적용 · live | Scheduler mode, weekly and Fable ceilings, usage freshness, Codex model, effort and Fast, Grok effort, model routing toggle, default quota display, email masking, terminal effects, Fable bar and raw capture toggle. |
| 재시작 후 · next daemon start | Anthropic and Codex upstream addresses, default routing group and empty-group behavior, gradient speed, capture body limit, proxy port and request size limit. |
| 이 탭만 · this tab | Reset time format. The subscription list can also override display preferences locally. |

Compare the saved and running values. The console does not restart the daemon.
After a port change, coordinate the daemon restart with a change to
`LLMUX_URL` and restart the web service. Only send requests and provider
credentials to trusted upstreams. Review capture settings before enabling
storage of sensitive bodies. Email masking is a display preference. It
does not change web access. The deprecated raw retention field is ignored.
See [configuration](configuration.md) for file-only options.

## Inspect work as an administrator

**요청** shows live and completed requests. Expand a row for its origin,
account, timing, token counts, cost and input preview. Follow **작업 보기**
when available or open a completed request's captured record.
A request whose client hung up before it got an answer says **중단**, with
status 499, and is listed under **오류·중단**. Neither the errors of its task
nor the flag for three errors counts it. The error totals under **사용량** do,
as they count every status from 400 up.

**작업 상세** opens from a task title.

- **개요** breaks down instructions, tools, files, requests, cost, tokens,
  duration and errors. Inspect individual outcomes, PR and issue links,
  context fill, working folder, branch, client version, OS, MCP servers
  and the subscription accounts used when available.
- **작업 로그** groups tool calls, arguments and results by instruction.
  **대화** shows the conversation. **에이전트** shows subagents when their
  transcripts are available on the daemon host.
- **Claude Code 화면** reconstructs the terminal with its welcome box,
  prompts, tool results, diffs, todos, thinking indicators and status line.
  Expand a tool line to see its full result. Hover for timestamps.
- **요청** shows the newest requests first. Filter by kind and load older
  entries by scrolling, in pages of 25, 50, 100 or 200. New requests appear
  above your current position. The session index keeps the newest 4,000
  requests per session and indicates when older entries were dropped.
- **원문** opens a captured record in the [raw viewer](ai-debugger.md).
  Inspect headers and bodies for Request and Response, plus Upstream Req
  and Upstream Resp when recorded. The JSON tree expands the last message.
  For a streaming response you can inspect both the assembled message and
  the individual SSE events. Expand nodes and long strings or switch to
  captured text (원문) or formatted text (원문(정렬)).
- **복사** copies the body, **curl 복사** copies a command and **전체 복사**
  copies all legs. **구간 저장** and **전체 저장** download one part or the
  entire record. Known credential headers are redacted. **Bodies can still
  contain secrets.** Review before copying, downloading or sharing.
  Replaying a request can consume quota.

For sessions on another computer the host usually has no transcript.
The console reconstructs details from the newest captured main request.
A request longer than `raw_io.max_body_bytes` keeps its start and loses its
end, so the newest messages before the last answer can be missing. **기록 출처**
then says **뒷부분 잘림**.
Without raw capture (`raw_io.enabled`), or if that record is unavailable,
some details cannot be recovered.

## Administrator usage and logs

**사용량 → 사용자별** shows usage by issued client key. Choose 1 hour, 24 hours,
7, 14, 30 or 90 days, or all available history. Filter by model. The
request, error, token and cost totals come from `/llmux/keys/usage`. Open
a row for active and recent work, models and accounts used. Current work
and the estimated 24-hour trend cover all models independently of the filter.

- **이전 키 사용 중** means a client on the daemon host used the previous key
  secret within 24 hours. Those requests count against the same key during
  the seven-day rotation grace period. Check the last use and update the client.
- **키 없음 · 이 머신** covers traffic from the host without a client key,
  including local consoles and automation.
- **통계** shows the 24 or 72 hour heatmap and 7, 14, 30 or 90 days of daily
  history. **기간별** groups usage by hour, day or month. **성능** lets you
  inspect daily samples by the daemon's local day. A missing sample is a gap. **로그** shows
  recent filtered diagnostics and supports pausing the view.

## Numbers

### Reading costs

Administrators see the API-equivalent cost, not a subscription invoice.
**사용자별** uses the daemon’s rolling key store for the selected window and
models. The 24-hour trend uses all session activity. Calendar and performance
charts use the daemon’s bucketed history, which may be incomplete.

| Display | Meaning |
|---|---|
| `$0` | The price is known to be zero. Local answers and native Claude token counts cost nothing. They count as requests, not measured inferences. |
| `$0.750+?` or **추정 비용 (일부)** | The known subtotal is $0.75 in this example. **일부 비용 미포함** means some costs are missing. The subtotal still contributes to the total. |
| `—` | No amount can be shown. An incomplete quote with a zero subtotal is not a free request. An absent token count is not a measured zero either. |
| `≈` | An estimate: older activity with no saved quote, or a model without its own price, charged at a default rate of its family or provider. Board cards say **기본 단가 포함** instead. |

A dispatched inference without usage has an incomplete price. If only one
side was reported, `tokens.missing.input` or `tokens.missing.output` marks
the gap. Requests and copied rows keep the reported side. An aggregate token
count with `+?` includes only the measured tokens. The key drawer and its
model rows track input and output separately. A missing price alone never
hides a measured zero.

For requests, keys and models, `priced: false` marks an incomplete price and
`group_rate: true` an amount that includes a family or provider default rate.
In **기간별**, only a row with `rate_known: true` can contribute a partial
`cost_usd`. Older ledger rows without this evidence cannot establish a charge.

### How session estimates work

- Session and hourly totals use the saved `activity.jsonl` quote, even if a
  price override changes or the web server restarts after the request leaves
  the live list. A dashboard update replaces it only for the same tenant,
  request ID and exact finish millisecond (`at_ms` live, `ts_ms` in history).
  Reused IDs after a restart count separately. The open detail refreshes
  when a quote becomes complete or newly learned rates change the estimate.
- A daemon quote already includes advisor calls, compactions and billed
  fallback attempts. Their tokens also count toward the session total.
  The console never estimates on top of a partial quote: it cannot tell
  which components were priced, even when the known components were free.
- For older rows without a quote, the console estimates each component from
  its own counters, model and price class. An explicit missing rate on a fully
  measured request (`priced: false`, zero and no sub-inferences) also clears
  a stale quote and restores the estimate. It remains marked incomplete.
  Without counters, an attempted inference adds no invented average and
  stays incomplete, even when its old record has no `priced` or `cost_usd`.
  Older writers could substitute zero for either missing counter. On history
  load, if a record has neither `explicit_zeros` nor any `missing` flag, each
  zero input or output is unconfirmed, even alongside a positive counter.
  This applies to sub-inferences too. The console keeps saved quotes and excludes
  a main turn with unconfirmed counters from the current context meter.
  Free counts, rejections before routing and unbilled refusals remain separate.
- A partial hour or day with `rate_known: true` can establish the rate for
  measured counters. For example, $8 for two million known input tokens can
  price an older million-token input at $4. This says nothing about the
  output rate. When rates cannot be solved, only complete model rows supply
  request averages. These exclude `non_inference_requests` and sub-inference
  charges. No average is applied to a sub-inference. An unresolved component
  contributes no dollars and marks the estimate incomplete.
- The calculation separates short and extended cache writes (Claude 1h,
  OpenAI 12h), and includes the per-search fee. If only one cache lifetime
  was observed, its rate stands in for the other. The console solves separate
  rates for `price_classes` (long context, Fast, dated rates) and standard
  rates for the remainder. Falling back to the standard rate for an unsolved
  class can understate the estimate. An unbilled refusal costs nothing.

### Context fill

Administrators see the estimated percentage on the task list and board. Open
**작업 상세 → 개요** for the token breakdown. At 80% the console flags the
session. The percentage can exceed 100%. It does not predict when the client
will compact the conversation.

- **Usage** comes from the latest successful main response with complete,
  nonzero usage (`user`, `sdk` or `other`, including tool continuations).
  Failed or aborted calls, subagents, recaps and compactions do not replace
  it. A partial measurement contributes to totals but cannot replace a
  complete reading. Older rows without a gap marker still work. Fresh input,
  cache reads, cache writes and output count once. Extended writes are a subset.
  Unlike session totals, this excludes earlier turns and sub-inferences.
- **Window** comes from the selected `/llmux/models` row. Activity and history
  can record `context_model` for lookup without changing the served `model`
  used for totals. Without that hint, only the recorded ID or alias is available.
  For example, 300k on Grok 4.7 is 60%, including its `-build` and `-build-fast`
  names. A Claude Code session on a Codex model counts to the row's
  `codex_context_window`, 872,000: 300k is 34% on `gpt-6.2-sol` and on
  `gpt-6.2-sol[1m]`. That holds however Claude Code was started, because the ChatGPT
  backend [refuses about 936k](models.md#the-codex-1m-rows) from any client, and no
  such conversation reaches the 1M of the paid API. [Why this may differ from Claude Code](faq.md#why-does-the-dashboard-show-60-when-claude-code-shows-more-room).
- **Codex picker**: a validated `codex_context_window` on a Responses activity
  row takes precedence even after a catalog change. It reflects local cache limits
  and supported [launcher overrides](models.md#codex-model-picker). For example,
  500k of a 600k extended Astra picker window is 83%. A raw SDK call to the same
  endpoint without a picker hint uses public `max_context`: 750k of the 1M row
  is 75%. Older history and custom catalogs without a hint also use the public
  row. A zero hint means an unresolved override. Unknown capacity or no
  measurement hides the percentage.
- **Model changes during a turn**: a picker override, including an unresolved
  one, belongs to the selected row. If Grok 4.5 serves a 4.7 request, the
  dashboard uses 4.5’s catalog window, not either picker override. The two
  4.7 Build names keep the 4.7 window but retain their own billing IDs.
  For Claude Messages, the [1M beta](faq.md#does-a-bare-claude-opus-46-request-get-a-1m-meter)
  selects the serving model’s extended row if it exists, even after fallback.
  The router records this choice at completion. It does not rewrite old history.

### Session identity

The client label and icon follow the main turn's protocol, independently of
which provider served the model. An in-flight request can supply the client
before the first measurement but cannot replace a measured main turn.

Managed Codex 0.177.4 sends `thread-id` without `metadata.user_id`. For these
requests, llmux derives a tenant-scoped `codex_session_id` from the thread UUID.
The administrator's task, activity link, detail and request pages use the same
`c-<uuid>` display key, live and on replay. It is not a billing or upstream ID.
Client metadata and labels can name only bare UUIDs. Managed threads use
captured requests, never local Claude Code transcripts or subagents. Cache keys
never identify conversations. Without either session signal a request counts
toward usage but has no card. Members and account managers see only the public
task summary, not the session ID, model, context, cost, warnings or links.
