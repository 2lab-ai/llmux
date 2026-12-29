# llmux operational reference

This is the detailed, operational half of the docs: every command, the daemon/dashboard model, the configuration reference, the scheduling policy, model routing details, and the Codex backend. The conceptual overview — what llmux is and why — lives in [the root README](../README.md).

## Commands

| Command | Description |
|---|---|
| `server [--port N] [--no-tui] [--log-to DIR]` | Start the proxy. `--log-to` writes one file per request with credentials masked. If a llmux daemon already owns the port, attach to it instead. |
| `run [--codex] [--force] [--no-model-picker] [-- args]` | Ensure the local daemon is running, then spawn `claude` or, with `--codex`, `codex` pointed at the proxy. `--force` restarts the daemon even if a same-version one is already up. |
| `stop` | Stop a running server gracefully via `POST /llmux/shutdown`. |
| `restart` | Cooperatively drain a running daemon, then respawn it from this binary after an upgrade. |
| `login [--api \| --codex \| --grok \| --openrouter [--paste] \| --gemini]` | Add a Claude account via browser OAuth; `--api` pastes an Anthropic API key; `--codex` runs the ChatGPT OAuth flow, falling back to importing `~/.codex/auth.json`, to add a Codex account; `--grok` runs the xAI device-code flow; `--openrouter` runs the OpenRouter OAuth PKCE flow in the browser and mints a long-lived `sk-or-v1-…` key. `--paste` (only with `--openrouter`) prompts for an existing key instead of opening a browser — and is also the automatic fallback when the browser flow cannot complete locally. `--gemini` prints a Google terms-of-service warning, then runs the Google (Antigravity) OAuth flow in the browser (callback on `localhost:51121`), falling back to importing the Antigravity CLI login ([Gemini backend](#gemini-backend)). |
| `import [--from PATH \| --json JSON]` | Import credentials from a teamclaude config, `~/.claude/.credentials.json`, a Codex `~/.codex/auth.json`, an Antigravity CLI login (`~/.gemini/antigravity-cli/antigravity-oauth-token`), or inline JSON. |
| `dashboard` | Open [the dashboard](#the-dashboard) of a running daemon, over HTTP. |
| `env [--codex]` | Print shell exports for Claude Code, or OpenAI-compatible exports plus a Codex provider command. |
| `status [--json]` | Show client/server/update sections plus per-account quota; exits 1 when no server is running. |
| `accounts [-v]` | List configured accounts; `-v` adds quota/cooldown detail. |
| `usage [--json]` | Per-account weekly summary from the target daemon: 7d used, % of the 7-day window elapsed, burn rate (`used ÷ elapsed`; `1.00x` = on pace to reach 100% exactly at reset, `n/a` in the first 1% of the window), Fable weekly used, and time to the 7d reset. `--json` emits `{"accounts": [...]}` with `name`, `group`, `type`, `logged_in`, `status`, `seven_day` and `fable_weekly` (`null` when the account has no such window); fields are additive-only. Exits 1 when no server is running. |
| `accounts refresh [ACCOUNT]` | Re-read usage from the provider NOW, on the target daemon, for one account or every supported subscription account. Per-account failures stay visible and the command exits nonzero if any requested account failed. |
| `accounts resets ACCOUNT` | List the account's upstream rate-limit reset entitlements. Read-only — it can never redeem. |
| `accounts reset ACCOUNT [--credit-id ID] [--request-id ID] [--yes]` | Redeem exactly ONE rate-limit reset. A TTY confirmation names the account and the reset; a non-TTY requires `--yes`. Without `--credit-id` it spends the credit that expires first. The request id is minted by the client, printed before the send, and must be REUSED (`--request-id`) to retry an uncertain attempt. |
| `remove <name> [--yes]` | Remove an account by name. |
| `key new --name L [--email E] [--account-manager\|--admin]` | Issue a downstream client key (multi-tenant). The secret is printed once and never stored. |
| `key role <id-or-name> account-manager\|default` | Grant or remove subscription management on a single ordinary key. An administrator can also use **설정 → API 키 권한** in WebUI. |
| `key list` | List issued client keys (id, name, email, kind, state, prefix). A key whose pre-rotation secret was sent since the daemon started gets a second line with the count and how long ago the last one came. |
| `key suspend\|resume\|remove\|rotate <id\|name>` | Suspend/resume/revoke/rotate a key. Takes effect on the very next request — no restart. `remove` is a soft-revoke: usage history keeps its name/email. `rotate` issues a new secret under the same attribution id; for 7 days the old secret is still metered to the key when a client on the daemon's own machine sends it to `/v1/messages`, and refused everywhere else (see [Multi-tenant client keys](#multi-tenant-client-keys)). |
| `key pools <id\|name> [POOL…]` | Set the key's extra pools, walked after its own pool and before `shared`; no pools clears the key's order so it follows the default order (see [Subscription pools](#subscription-pools)). |
| `pool assign ACCOUNT POOL [--until reset\|TIME]` | Move a subscription into a pool on the target daemon: `global` (or `shared`), `key:<key id or exact name>` for that key's own pool, or a named pool. `--until` records when the loan ends: `reset`, an RFC3339 time or epoch seconds, at most 30 days ahead. Applies at once, no restart. |
| `pool new NAME [--mode default\|round-robin]` · `pool mode POOL default\|round-robin\|follow` · `pool rm NAME` · `pool default [POOL…]` · `pool list` | Create a named pool (or replace its mode), set the mode of a named pool or a key's own pool (`key:<key id or name>`; `follow` = the scheduler's mode), delete an unused one, set the default order (no pools clears it), and list every pool with its mode, members and the keys that list it. |
| `me` | Show the pools your key walks on the target daemon, in walk order, with each pool's subscriptions (state, weekly use, time to reset, loan end) and which one served you last. Uses the key the CLI already sends: `remote.api_key` in remote mode, `proxy.api_key` locally; a default issued key is enough (see [Your own pools](#your-own-pools-llmux-me)). |
| `api <path>` | Debug: GET an upstream path with the current account's credentials. |

## The dashboard

`llmux dashboard` opens the dashboard of the running daemon; `llmux server` starts a daemon with the dashboard in the same terminal. It has seven screens. `1`–`7`, `Tab` or a click opens one, `Esc` goes back and then Home.

| Screen | What it answers |
|---|---|
| `1` Home | Is something wrong, how much quota is left and will it last, what today cost, what is running |
| `2` Accounts | Every account: state, quota, reset credits, and everything you can do to it |
| `3` Requests | Every request, live and past, with a filter, by request or by conversation |
| `4` Usage | Cost, tokens and requests per hour, day or month, by model, provider, account or client key |
| `5` Speed | Tokens a second, time to the first byte and failures per model, day by day |
| `6` Logs | The daemon's log, live, with a filter and repeated lines folded |
| `7` Settings | Every setting in one list, with what it does, its default and when a change applies |

![Home: quota per account with the pace it is used at, today's cost, running and latest requests](../screenshots/llmux-dashboard-home.png)

The pictures here are drawn with invented accounts and amounts.

Three keys work everywhere. `:` finds a screen, an action or a setting by name: `:` `codex effort` `Enter` opens the list of efforts. `?` lists the keys of the open screen. `q` quits. The bottom row shows the keys of the open screen, as many as fit; `… +N more` counts the rest.

The top row says what is wrong now, worst first: as much as fits, and how much more there is. `!` lists it all. With nothing wrong it says `All good`. An account you paused is never on that list. After a start the daemon answers at once and reads its old requests in the background; until that is done, or has failed, the row says `Still reading old requests, the sums are too low`. If the daemon stops answering, the row says how old the screen is and the dashboard keeps trying.

### Home

One line per provider: how much of its accounts' weekly quota is left together, and whether it lasts until the next reset if the week goes on as it began (`runs out in 1d 5h, 1d 4h before the next reset`). Under it one row per account that can serve, and one row that names the paused and signed-out ones. Under the quota or beside it, today's cost with the last 24 hours and the most expensive models. Below, the running requests first and then the newest ones.

`Enter` opens Requests, `e` the failed ones, `a` Accounts. `u` switches the bars between left and used, `t` between how long until a reset and when it is; both keep for this session.

### Reading account quota columns

- **The bar** is what is left of the week's quota (or used, after `u`). The line in it is the even pace: where the bar would end if the week were used evenly. A bar that ends before the line is being used faster than that.
- **left**: the percentage, or `not read yet`, `cannot be read` (the login ended), `pays by use` (an API key has no weekly quota).
- **resets**: when the week starts again.
- **runs out**: when the account is empty if the week goes on as it began, `no` when it lasts until its reset. Orange when it does not last.
- **Fable**: what is left of the separate weekly Fable quota (Claude accounts).
- **now**: `N running`, `next request` (the next one goes here), `ready`, or why it cannot serve.

There is no 5-hour column: no provider reports a 5-hour window any more, and since 2026-11-10 llmux neither reads, stores nor gates on one.

### Accounts

A row shows the account's plan, its state, its quota, its reset credits and the tokens it served; what does not fit drops from the right. The selected account is explained beside or under the table: why it cannot serve, what fixes it, its limits, its login and when its quota was read.

`Enter` or a right-click opens the list of what can be done to it:

| Key | What it does |
|---|---|
| `Enter` in the menu | Use this account next. A paused account has to be resumed first |
| `p` | Pause or resume |
| `L` | Its own limits: the share of the week, and of Fable, at which llmux stops using it |
| `d` | Who it serves: everybody, one client key, or a named pool ([Subscription pools](#subscription-pools)) |
| `f` | Read the quotas again, now |
| `R` | Use one reset credit ([below](#usage-controls-refresh--resets)) |
| `r` | Remove it, after a question that names it and takes only `y` |
| `i` | Everything the daemon knows about it, including its past sign-in failures |

`n` signs in to a new account and `a` adds an Anthropic API key. All of this works the same on an attached daemon. `o` orders the accounts of a provider by name (`ai2` before `ai10`) or by which one is used next.

### Requests

One row per request, running ones on top. The number at the left edge is the status of a failed one; `cut` marks one whose client hung up before it got an answer (recorded as status 499, not counted as a failure in the header or by `status:err`). The selected request is explained beside the list, with why it failed, its timing and what each kind of token cost (only the total when a [configured price](configuration.md#reference-price-overrides-pricing) makes the parts not add up to it); `Enter` opens the recorded request and answer ([viewer](#raw-requestresponse-viewer)); nothing is recorded for a request that failed before the provider answered.

![Requests: the list, and the selected request with its timing and what its tokens cost](../screenshots/llmux-dashboard-requests.png)

`/` filters. Words match the model, the account, the client, the conversation and the text of the request. Fields narrow it:

| Field | Examples |
|---|---|
| `status:` | `status:429`, `status:5xx`, `status:err` |
| `took:`, `cost:`, `tokens:` | `took:>30s`, `cost:>1`, `tokens:>100k` |
| `model:`, `effort:`, `provider:`, `account:`, `client:`, `kind:`, `session:`, `via:` | `kind:user`, `provider:codex`, `via:openai` |

Terms on different fields all have to hold; two values of one field are alternatives (`status:429 status:5xx`); a leading `-` turns a term around (`-kind:subagent`); quotes keep words together. `e` shows only failures and `u` only what people typed; both are the same filter, typed for you.

`g` groups the requests by conversation: when it ran, how many requests it took, on which models and accounts, what it cost. `Enter` on a conversation shows its requests.

The list starts with what the daemon keeps in memory and reads further back from `activity.jsonl` as you scroll (`b` reads on at once). A dashboard attached to a daemon on another machine, also through a tunnel, cannot read that file and says so.

### Usage

A chart of the last days with a table of the same numbers under it. `m` switches between cost, tokens and requests, `g` between hours, days and months, `s` between model, provider, account and client key. `←` `→` pick one bar, and the table then shows that hour, day or month.

Costs are what the tokens would cost at the providers' API prices, sub-inferences and web searches included. They are an estimate, not your bill. A mark says how good a number is:

| You see | It means |
|---|---|
| `$0` | It cost nothing: counting tokens, a request refused before a model ran, or a price set to zero. |
| `$12.40+` | At least this. The provider did not report some of the tokens, or some of it has no known price. |
| `~$12.40` | Some of it ran on a model without a price of its own and is counted at the price of its family or provider. |
| `no price` | None of it has a known price. |
| `900+` or `—` tokens | Some of the requests did not report this count, or none did. |

Hours and days are the daemon machine's local time. The daemon keeps 72 hours, 180 days and all months.

The client-key table has its own windows and model filter ([Keys usage](#keys-usage-windows-model-filter-durable-history)).

### Speed

One row per provider and model that answered at least ten requests: output tokens a second, time to the first byte, the share that failed, and the number of requests on the latest day with traffic. Beside each number is its trend over the last 7, 14, 30 or 90 days (`d`). Nothing here comes from test requests.

- **tok/s** is output tokens over the whole duration of the requests, waiting included. The request's own page on the Requests screen also gives the speed once output began, when enough of the time lies after the first output to say so.
- **first byte** is measured from when the serving attempt was sent to the provider: the time llmux spent choosing an account, renewing a login or waiting out a limit is not in it.
- **failed** counts an answer that broke off or ended in an error as failed, although the client already had a `200`. An error notice that a complete answer follows does not count.
- A day without requests is a dot, never a zero.
- Codex fast mode is measured apart from the normal speed of the same model.

The numbers come back from the request log after a restart and are kept for 90 days.

### Logs

The daemon's log, following new lines. The row under the filter names the kinds of lines that come most often. Three start hidden: `routing` and `request finished`, which llmux writes for every request, and `compatibility`, a note on every Codex request that left something out. A click on a name hides or shows its lines, `x` hides those like the selected one. A line that repeats within a minute is one row with a count (`×6`).

![Logs: warnings with their request number, repeats counted, routine lines hidden](../screenshots/llmux-dashboard-logs.png)

- `/` filters: words, `level:warn` (and worse), `from:auth` (which part of llmux), `account:`, `id:` (a request number), `model:`, `status:`, `-word`.
- `w` keeps warnings and errors without the hidden kinds; a filter that names something looks through those too.
- `n` and `N` jump to the next and the previous one, `a` shows every line again.
- `Enter` on a line about a request opens that request, also on an error line that does not carry the request's number itself.
- Moving up holds the list still while new lines arrive; `End` follows again.
- `y` copies the line.

The daemon keeps its last 5,000 lines in memory for this, and 1,000 warnings and errors beyond them (`GET /llmux/logs?after=N`). Attached to a daemon from before 2026-12-25, the screen reads the log file when the daemon is on this machine.

### Settings

Every setting in one list, searchable with `/` (`changed` lists the ones that differ from their default, marked with a dot). The selected one is explained beside the list: what it does, its value now, its default, what it takes, when a change applies and its name in the config file.

![Settings: the efforts Codex can be set to](../screenshots/llmux-dashboard-settings.png)

`Enter` changes it. A switch flips at once, a setting with a few values opens the list of them, everything else a text field that says what it takes. `d` puts the default back. A change that can cut off traffic is asked about first.

A change is checked by the daemon, stored in its config file, and either used at once or after the next `llmux restart`; the row says so (`3456 → 4000  after a restart`) until the restart has happened. The daemon checks with the same table the screen is drawn from (`src/settings.rs`, served by `GET /llmux/settings`), so a value the screen takes is a value the daemon takes. What is only in the file or behind another command (prices, model lists, client keys) is named at the end of the list.

### Selecting text, copying, narrow terminals

- `v` gives the mouse back to the terminal so you can select text with it. The screen holds still until `v` or `Esc`.
- Below 170 columns the panes beside a list move under it or drop their least important columns. 80×24 is the smallest size every screen is laid out for.
- Text fields move with `←` `→` `Home` `End` (`Ctrl+A` `Ctrl+E`) and by word with `Ctrl`; `Ctrl+U` `Ctrl+K` `Ctrl+W` cut and `Ctrl+Y` puts it back. A pasted line break never submits, and outside a text field a paste does nothing. An API key is drawn as dots, in every frame.
- Colours follow the daemon's theme ([TUI theme](configuration.md#tui-theme)). With `NO_COLOR` set to anything (<https://no-color.org>), nothing depends on colour. `LLMUX_REDUCED_MOTION` stops the spinners. `LLMUX_AMBIGUOUS_WIDE=1` is for terminals that draw line glyphs two cells wide, as some do with Korean, Japanese and Chinese locales.

### Usage controls (refresh · resets)

An external reset does not invalidate llmux's observed quota window, so a freshly reset account can keep reading as exhausted. Two controls fix that, and both act on the daemon. Two providers carry reset entitlements: **Codex** (ChatGPT rate-limit reset credits, read from WHAM) and **Claude** (usage-limit reset grants — the "Limit resets" card under claude.ai Settings → Usage — read from the same `/api/oauth/usage` document the poller uses, with `cedar_ember=1`). Grok, Gemini, API-key and OpenRouter accounts have none and answer 422.

Claude grants are gated upstream on the client **surface and version**: the endpoint answers `ineligible_reason: surface` to an unidentified client and `cli_version` to a Claude Code identity below its floor, so llmux reads and redeems them as `claude-cli/<version> (external, cli)`. The version defaults to the one probed at ship time and is overridable with the `claude_cli_version` config key (see [configuration.md](configuration.md)) — if every Claude account's credits start reading `not for this account (cli_version)`, raise it; no rebuild needed. No Claude redemption has been executed live as of 2026-10-06; the read path and the consume request/response shapes come from the claude.ai web bundle and a live read.


- **Refresh.** `f` on the Accounts screen reads every supported account again; `Read quota again` in an account's menu, or `llmux accounts refresh ACCOUNT`, reads one. A refresh performs a real upstream usage read (no inference request is sent), bypasses scheduler eligibility and the idle-probe cooldown, and changes no pause/health/operator state. A failed read keeps the previous observation and reports the error — it never blanks the bars. Opening the Accounts screen requests ONE refresh when the reset inventory is missing or older than 60 s; `f` has no such floor. The daemon reads accounts one by one (up to 15 s each), so the CLI and an attached TUI wait up to 10 minutes for a refresh of every account and up to 4 minutes for any other control call. The TUI keeps drawing and taking keys meanwhile, but runs one control operation at a time.
- **Subscription plan.** The daemon learns each account's plan by itself — no configuration. A Claude account's plan comes from `organization.rate_limit_tier` of Anthropic's `/api/oauth/profile` (read at daemon start, every 10 minutes while some account's plan is still unknown — an expired token is never used for the read — and every 6 h once all are known), a Codex account's from the `chatgpt_plan_type` claim of its access token. `GET /llmux/status` reports it per account as `plan` (a short label: `max20`, `max5`, `pro`, `promax`, …) plus the upstream value verbatim — `rate_limit_tier` for Claude, `plan_type` for Codex — and null when not known. `llmux status` prints it beside the remaining weekly quota (`max20 · 7d 66% left`), and the Accounts screen has a `plan` column. The plan is display data only: scheduling never reads it, and a bare `max` from an old credential is never read as x5 or x20.
- **Personal or team.** Each plan also says whether the account is a personal subscription or a seat in a team. A Claude account's answer comes from `organization.organization_type` of the same profile read — `claude_max` / `claude_pro` are personal, `claude_team` / `claude_enterprise` are team (the mapping Claude Code itself uses); a Codex account's from its plan word — `team`, `business`, `enterprise`, `edu` are team, `free`, `go`, `plus`, `pro`, `promax` personal. This matters because the label alone cannot tell them apart: a Claude Team seat can carry the `default_claude_max_5x` tier and so reads `max5`, like a personal Max x5. The label keeps that capacity meaning (consumers weigh it); a Claude tier that names no plan now falls back to the organization's plan word (`team`, `enterprise`, `pro`, `max`) instead of no label. `GET /llmux/status` adds `account_type` (`personal` / `team`, null when not known) and the Claude values behind it — `organization_type`, `plan_name` (Anthropic's own name for the plan, e.g. `Ultra` for Max x20) and `seat_tier`. Where it shows:
  - `llmux status`: `max5 team · 7d 66% left`, `max20 personal · 7d 66% left`; a plan word that already says team is not repeated (`team`).
  - The Accounts screen: a team seat reads `max5 team`; `i` in an account's menu shows the upstream values too.
  - [Web console](web-dashboard.md) administrators see the plan and type (팀 or 개인) below the account name in 구독 when known. Hover that line for upstream values.
  - The same email address cannot yet hold a personal login and a team login side by side: Claude accounts dedupe by `account_uuid`, which the two logins share, so the second login replaces the first (the row then shows the new plan and type).
- **Reset inventory.** The `credits` column and the selected account's `credits` line say how many resets it owns, how many are usable now, when the first one ends, and why one cannot be used. What was not read is never shown as 0. `llmux accounts resets ACCOUNT` prints the same inventory with per-credit detail: every credit's `expires` line shows the local time, the countdown and the raw upstream timestamp (Codex credits and Claude grants alike; a Claude grant also says which windows it clears and how many uses remain).
- **Redeem one reset.** `R` on the Accounts screen asks about the selected account: the question names it, its credits and what one spends. `y` uses the credit that ends first; every other key keeps it. When the server reports none usable now, the question (and `llmux accounts reset`) says that the provider may answer `nothing_to_reset` or `no_credit`. A redemption whose outcome is unknown is named with its request id, and `y` then asks about that same one, also when only the daemon still holds it, for example after the dashboard was restarted. `llmux accounts reset ACCOUNT` is the shell equivalent and refuses on a non-TTY without `--yes`. A new redemption requires a fresh entitlement read showing a redeemable credit; unknown or zero inventory refuses before any redemption is attempted. Codex redeems through WHAM's `consume`; Claude posts `{program, grant_id, request_id}` to the account organization's `reset_rate_limits` route (the organization id is read from the profile endpoint first — a failure there spends nothing). A Claude grant is redeemable only while the server reports it `usable_now` (the projected credit status `available`); `blocked` means a grant that only applies once a limit is hit.
- **Idempotency.** The client mints the redemption's request id, prints it before sending, and holds it until a terminal outcome (`reset`, `already_redeemed`, `nothing_to_reset`, `no_credit`, and for Claude `cooldown` — a post-reset cooling period, nothing spent). Claude's `unavailable` answer is treated as uncertain, exactly as the web client does: retry with the same id. Closing the TUI dialog does not abandon a pending redemption, and a retry reuses the SAME id — a fresh key could spend a second reset. On an uncertain outcome the CLI prints the exact `--request-id` invocation to repeat. Only the daemon's own typed refusal (busy, no redeemable credit, unsupported, unknown or replaced account, invalid request, receipt not saved) means that nothing was sent: it is reported as `refused` (the CLI adds the request id), and the TUI drops the request it had just created. A refused retry never drops the earlier request, which may have been spent. Every other error answer, such as a proxy's 502 page, is an unknown outcome: the id is kept and named for the retry. `already_redeemed` means the replay spent nothing extra. If the follow-up usage read fails after a successful redemption, that is a success with a stale-read warning, not a retryable failure. If the account was replaced while its redemption was in flight, the outcome is still reported and the new account's reset data stays untouched.
- **Forced switch.** `Use next` in an account's menu (or `POST /llmux/switch`) refreshes that account's usage BEFORE committing, including when it is already the active account — re-selecting is how you force a fresh read. The client no longer pre-judges eligibility from cached windows (a stale 100% could otherwise block the very switch that refreshes it); the pool remains the authority on pause, auth and cooldown, and a failed pre-switch refresh is shown as a separate warning rather than as a failed switch.

### Signing in from the dashboard

`n` on the Accounts screen asks which provider: Claude (Anthropic OAuth), Codex (ChatGPT OAuth), Grok (xAI device code: it prints the address and the code, opens the browser when it can, then waits), OpenRouter (a browser login that makes an `sk-or-v1-…` key) or Gemini (Google OAuth, after the same terms-of-service note as `llmux login --gemini`, see [Gemini backend](#gemini-backend)). `1`–`5` starts one at once. The OAuth flow runs in the client that owns the keyboard, and the minted credential is injected into the daemon — in-process locally, over `POST /llmux/inject-account` when attached — so the account serves traffic without a restart and `n` is live in attach mode too. On a client with no browser (a headless SSH session), `n` refuses with the `llmux login` fallback hint instead of starting a flow that would hang.

**Login identity and re-login.** A Claude OAuth login identifies the account by the `accountUuid` on its profile. If the profile fetch fails, or the profile carries no stable `accountUuid`, the login now **errors and saves nothing** — the freshly minted tokens are discarded with it — instead of storing an unidentified placeholder account that the next login would duplicate rather than update; re-running the login is the remedy. An identified profile with no email is named after its uuid. **Logging in again with an account you already have replaces the credentials in place and keeps the established local account name**, even if the profile email has since changed: operator pause, per-account limits, quota windows, cooldowns, in-flight leases and the sticky current selection are all keyed by that name, so a rename would silently resume a paused account and drop its ceilings. The account name is a stable local label, not a mirror of the current profile email. On a running daemon the re-login takes effect without a restart, and a credential that ACTUALLY changed also clears an authentication-failure bench back to healthy — re-applying byte-identical credentials (a pause toggle, an `import`, a re-inject of the same bytes) never resurrects a failed account. Work that started before the re-login and carries the retired credential — an in-flight request's 401, a dead refresh token, a background refresh or usage poll — is discarded rather than applied, so it can no longer re-bench the account or overwrite the fresh credential in memory or in the config file; a genuine 401 from the CURRENT credential still benches the account. Design detail and the races behind these guards: [re-login trace](keys-history/relogin-trace.md).

## Install and launch details

### Homebrew channels

Pick one channel. On Linux, install the [Qt and KDE runtime packages](../llmux-islands-linux/README.md#install-with-homebrew) before the app.

| Channel | App and CLI | CLI only |
| --- | --- | --- |
| Stable | `brew install 2lab-ai/tap/llmux 2lab-ai/tap/llmux-islands` | `brew install 2lab-ai/tap/llmux` |
| Preview | `brew install 2lab-ai/tap/llmux-preview 2lab-ai/tap/llmux-islands-preview` | `brew install 2lab-ai/tap/llmux-preview` |

Both channels select `LlmuxIslands.app` on macOS or `llmux-islands-linux` on Linux (x86_64 or arm64). See [installing Islands](llmux-islands.md#install) for cask-only installs, Homebrew trust and how to launch the app.

### Channels and updating

llmux is distributed through the [Homebrew tap](https://github.com/2lab-ai/homebrew-tap) on two channels: `stable` (formula `llmux`) and `preview` (formula `llmux-preview`). The active channel is derived from what brew has installed — with both formulae installed, the one linked as the `llmux` command is the channel — and there is no config field.

```bash
# Print the current channel
llmux channel

# Update in place on the current channel (brew upgrade), restarting the
# daemon if the binary changed or the running one is a different build
llmux update

# Switch channels now: the old formula is uninstalled (or kept but unlinked
# when other formulae need it), the new one installed or upgraded and
# relinked, the llmux-islands cask mirrored, and a running daemon restarted.
llmux channel preview
llmux channel stable
```

`llmux update` also restarts a running daemon whose version differs from the binary brew has installed, so a daemon left behind by an out-of-band `brew upgrade` — or by a restart skipped on an earlier run — converges instead of reporting "already up to date" while serving the old build. The comparison is server-vs-installed-artifact (`<installed llmux> --version`), not against the `llmux` process you invoked, which may itself be a stale keg or the other channel's binary.

### Account authentication and usage history (preview)

`i` in an account's menu on the Accounts screen opens everything the daemon
knows about it, with a scrollable **authentication / usage history** at the
end. Each entry shows when it happened, the source of the request, the HTTP
status when one was seen, the safe OAuth reason, the login state that followed,
and when the quota is read next. The `why` line of the selected account puts
the reason its login ended before a later failed quota read.

`400 login expired` means the scheduler recorded HTTP 400 when it excluded
that account and classified why (see
[Account authentication failure status](#account-authentication-failure-status));
the history keeps the safe OAuth reason behind it. `400 auth X` is a failure
whose cause was not classified, and `auth X` means no HTTP status was
available — it does not prove credentials were deleted. Usage HTTP 429 means a rate-limited gauge read and does not revoke
authentication. A Claude usage 403 is recorded as an exclusion only when the
credential guard applied it; Grok and Gemini usage reads remain informational.
Responses discarded after token rotation change neither poll health nor backoff.
A missing Gemini project records `skipped`, with no HTTP status or successful
poll timestamp, because no usage request was sent. The reset row's `last error`
belongs to the separate combined
usage/reset-inventory read; it is not the token-refresh error. After a request
401, a transient refresh outage (429/5xx/network) now returns retryable 502 and
keeps auth eligible; permanent refresh rejection or a second request 401 still
excludes the current credential.

A token refresh belongs to the daemon, for every kind of account that has one
(Claude, Codex, Grok, Gemini). Requests that meet the same expired token wait
for one refresh, and the new tokens reach the pool and `llmux.json` even when
every client has hung up; a stopping daemon waits up to 30 seconds for that. A
failed refresh answers requests with the same token for 60 seconds, unless the
account was signed in again. The background refresh takes one account every 10
minutes, the one that expires first; an account whose refresh failed is left out
for 15 minutes, then 30, 60 and at most 120, so the others get their turn. A
request that needs its token does not wait for that.

A changed credential from re-login / re-registration clears the previous poll
health and makes that account due for fresh usage on the next scheduling pass,
subject to the shared 10-second poll spacing. A fresh failed read starts a new
backoff and remains visibly degraded; unread usage is never fabricated as 0%.
Normal automatic token rotation keeps the existing rate-limit backoff. Results
and queued health events from a retired login cannot re-degrade its replacement.

History is local to the daemon, in private `account-history.json` beside
`activity.jsonl`, and reaches attached dashboards through each account's
`auth_history` field. It retains up to 64 receipts per account / 2048 total;
consecutive identical observations coalesce with first/last time and count.
Writes use a bounded background wake queue and an atomic 0600 snapshot capped
at 2 MiB (oldest receipts are dropped first). Raw
provider bodies, credentials and token hashes are not recorded. History before
the upgrade is **unknown**; existing logs are not silently imported.

### Release availability

See the [latest stable release](https://github.com/2lab-ai/llmux/releases/latest) for the current version. Preview tracks `main`.

**Linux Islands** first shipped on Homebrew with v0.2.28. The [compact workspace](llmux-islands.md#native-presentation-boundaries), local **Start coding** launcher, attention controls and four Statistics tabs came with v0.2.29.

[Claude WebUI sign-in](web-dashboard.md#connect-a-subscription) uses a one-time code that the operator pastes in the current source WebUI. Automatic return is not available for Claude. The earlier preview Islands handoff is superseded; no stable release includes either WebUI flow. See the [verification scope](../webui/README.md#approval-and-automatic-return) before treating a synthetic browser result as a live provider receipt.

The table below compares earlier stable releases through v0.2.27 with v0.2.29, which was cut from the same source as the preview of its day.

| Feature | Stable 0.2.25 (2026-10-08) | Stable 0.2.26 (2026-10-26) | Stable 0.2.27 (2026-11-21) | Stable 0.2.29 (2026-12-29) and preview |
|---|---|---|---|---|
| Authentication/usage history, re-login poll recovery, transient refresh handling | no | no | yes | yes |
| Classified auth-failure cause (`! 400 login expired`, `needs action:` block in `status`, `auth_failure` object, cause-first dashboard verdict); benched accounts not usage-polled | no | no | yes | yes |
| Login expiry forecast (`login_expires_at_ms`, `· login 12d` in `status`, `LOGIN EXPIRING` dashboard warning 5 days ahead) | no | no | yes | yes |
| Day-partitioned raw-io store (`store/raw-io/`, verified day archives, no retention deletion, `llmux raw-io`, `GET /llmux/raw-io/status`) | no | no | yes | yes |
| `llmux run` / `llmux run --codex`, the four backend groups, schedulers, raw request viewer, remote mode, issued client keys, `/model` picker lineup | yes | yes | yes | yes |
| macOS Islands first-run setup screens (connecting / needs attention / no accounts / ready) and the Start coding launcher (Claude Code or Codex, project folder, Open in Terminal) | yes (source `7fe64d1`) | yes | yes | yes |
| Authenticated local control between macOS Islands and the daemon (`llmux islands-connection --port N` handoff; `LocalControlAuth`) | yes | yes | yes | yes |
| [Claude WebUI browser sign-in](web-dashboard.md#connect-a-subscription): manual one-time code and account registration; automatic return not available | no | no | no | source WebUI |
| `llmux env --codex` | yes | yes | yes | yes |
| Haiku 5.5 catalog row (`haiku` → `claude-haiku-5-5[1m]`) | yes | yes | yes | yes |
| Numeric combined auth states in `status` / Islands | yes | yes | yes | yes |
| Gemini backend group (`llmux login --gemini`, the dashboard picker's Gemini row, `gemini` / `argon` models, Islands Gemini tiles) | no | yes | yes | yes |
| Gemini 4 Neon, Carbon and Hydrogen with `neon` / `carbon` / `hydrogen` aliases; every Gemini 4 thinking level as its own model id, as in Antigravity's picker (`gemini-4-neon-high` / `-xhigh` / `-medium` / `-low`); Antigravity client identity 2.34.0 with the persisted 2.23.1 default migrated at load ([models](models.md#model-sweep-2026-11-21)) | no | no | yes | yes |
| Claude Agent SDK bridge for Claude on the Codex and agy frontends (Node.js 18.14 or later): 0.3.321 (Claude Code 2.1.321, the Fable 5.2 floor) on stable 0.2.27; 0.3.354 (Claude Code 2.1.354, the Opus 5.6 / Sonnet 5.6 floor) on stable 0.2.29 and in preview | no | no | yes | yes |
| Claude Opus 5.6 and Sonnet 5.6 rows (`opus` → `claude-opus-5-6[1m]`, `sonnet` → `claude-sonnet-5-6[1m]`, new `opus-5-6` / `sonnet-5-6`; `opus-5-5` / `sonnet-5-5` stay on 5.5), Gemini Helium level rows (`helium` → `gemini-helium-high`), their prices, and adaptive thinking at `low` instead of thinking off on Sonnet 5.6 and Opus 5.6, on the native Messages path and on the Codex / agy routes ([models](models.md#model-sweep-2026-12-22)) | no | no | no | yes |
| `gemini` → `gemini-helium-high` (512K window) and `gemini.default_model` with the same default; a stored `gemini-3.8-flash-high` moves at load. Before: Gemini 3.8 Flash for both ([models](models.md#model-sweep-2026-12-27)) | no | no | no | yes |
| The dashboard's seven screens ([The dashboard](#the-dashboard)); before them, one overview with ten tabs, a `z` fold and a compact list (`V`) | no | no | no | yes |
| `GET /llmux/logs`, `GET /llmux/settings`, `POST /llmux/settings/set` | no | no | no | yes |
| Explicit Haiku 4.5 ids served by Haiku 5.5 on Claude Code / Agent SDK–shaped requests with default sampling and the bare `quota` probe (bare, custom-system or non-default-sampling requests still reach Haiku 4.5; row retired), Claude Code system block on the bare `quota` probe ([models](models.md#alias-semantics)) | no | yes | yes | yes |
| Subscription plan per account: `plan` / `rate_limit_tier` / `plan_type` in `/llmux/status`, `llmux status` lines (`max20 · 7d 66% left`), the Accounts screen ([Usage controls](#usage-controls-refresh--resets)) | no | yes | yes | yes |
| Personal vs team per account: `account_type` / `organization_type` / `plan_name` / `seat_tier` in `/llmux/status`, `max5 team` in `llmux status`, the Accounts screen's `plan` column, web plan and seat labels ([Usage controls](#usage-controls-refresh--resets)) | no | no | yes | yes |
| `llmux run --agy` / `llmux env --agy` and the Gemini API ingress (`/v1beta/models/…`), `agy.default_model`, Google-origin activity tint ([Running the Antigravity CLI](#running-the-antigravity-cli-through-llmux)) | no | no | yes | yes |
| Save mode: hold accounts whose weekly reset is after a cutoff (`POST /llmux/save-mode`, `scheduler.save_until`, `save_mode` in `/llmux/status`) ([schedulers](schedulers.md#save-mode)) | no | no | yes | yes |
| A `retry-after` 429 park lifts when the quota comes back (weekly reading falls 10+ points, or a reset is redeemed through llmux) ([Scheduling model](#scheduling-model)) | no | no | no | yes |
| A rotated key's old secret stays metered to the key for 7 days when a client on the daemon's machine sends it to `/v1/messages`, and gets a "rotated" 401 everywhere else; `retired_secret` on key rows, `이전 키 사용 중` on the web 사용자별 tab ([Multi-tenant client keys](#multi-tenant-client-keys)) | no | no | no | yes |
| Subscription pools: a subscription lent to one key or a named pool, each key's pool order, `llmux pool …` / `llmux key pools`, `/llmux/pools*`, `pool` / `pool_label` / `pool_until` / `current_by_lane` in `/llmux/status` and `/llmux/dashboard`, the Accounts screen's `only for` column and pool picker (`d`), `GET /llmux/keys`, `activity.jsonl` and raw-io ([Subscription pools](#subscription-pools)) | no | no | no | yes |
| A key holder's own view: `GET /llmux/me` for any live client key, `llmux me` ([Your own pools](#your-own-pools-llmux-me)) | no | no | no | yes |
| Dashboard themes: `tui_theme` `new` (dark violet, the default) and `classic` (the terminal's own colours), in the config, on the Settings screen and in the web console ([TUI theme](configuration.md#tui-theme)) | no | no | no | yes |
| Under `llmux run`, Claude Code compacts where a codex, grok or openrouter model really ends and shows that window in `/context`, instead of 1M for all ([models](models.md#where-claude-code-compacts)) | no | no | no | yes |

macOS Islands v0.2.24 predates authenticated loopback control. Upgrade the app and CLI together with `llmux update`.

Use the [Homebrew channel commands](#homebrew-channels) to install the matching cask and formula. `llmux channel preview` and `llmux channel stable` switch both when the cask is installed.

### How a preview reaches brew

A preview is published when the tap points at it, not when the prerelease exists. The `Preview` workflow's `publish` job creates `preview-<YYYY-MM-DD-HHMM>-<sha12>` and then, in the same job, renders `Formula/llmux-preview.rb` + `Casks/llmux-islands-preview.rb` from the exact assets it just uploaded and pushes them to [`2lab-ai/homebrew-tap`](https://github.com/2lab-ai/homebrew-tap) ([`.github/scripts/bump-tap-preview.sh`](../.github/scripts/bump-tap-preview.sh)). `brew upgrade llmux-preview` therefore sees a merge to `main` within one workflow run — no waiting.

- **Credential:** repository secret **`TAP_DISPATCH_TOKEN`** (a token with push access to the tap), consumed as `GH_TOKEN` through `gh auth setup-git`, so it lives only in the runner's ephemeral git credential helper and never in a remote URL or the log. This is the only tap credential this repo has; an earlier `TAP_PUSH_KEY` deploy key was referenced by the workflow but never registered, which made every bump silently skip.
- **Fail-closed:** a missing credential, a missing asset, or a failed push fails the `publish` job. Re-run the job — the release upload and the bump are both idempotent (a tap already at this tag is a no-op). The tap's own 6h `bump.yml` cron remains only as a backstop for builds published before this step existed.
- **Never rolls back:** if the tap already points at a *newer* preview minute the bump skips; if it points at a *different* build from the *same minute* the ordering is unknowable from the tag, so the job fails instead of guessing.
- **Regression test:** `.github/scripts/tests/bump-tap-preview.test.sh` (run by the `tap-bump-test` job, which gates `publish`) exercises clone → render → commit → push against a local git remote with a mocked `gh`, and pins every failure mode above to a non-zero exit.

### Source build

```bash
git clone https://github.com/2lab-ai/llmux && cd llmux
just build
```

`just build` runs `cargo build --release --locked`.

### Running Claude Code through llmux

`llmux run` spawns `claude` with `ANTHROPIC_BASE_URL` set (plus remote client authentication in remote mode) and passes arguments through after `--`. If nothing is listening on the configured port, `run` auto-starts a detached daemon and waits until it is ready.

It also makes Claude Code's `/model` picker list the llmux catalog, minus the gemini rows (Claude Code cannot select gemini models; see [Gemini backend](#gemini-backend)): `run` fetches `GET /llmux/models` from the proxy it is pointing `claude` at and prepends the lineup as `claude --settings '<modelPicker json>'` (no settings file is written, and the built-in Anthropic rows stay). `--no-model-picker` suppresses the injection, a `--settings` of your own in the pass-through args wins with one warning line, and a failed catalog fetch is a warning that never blocks the launch — see [`models.md`](models.md#claude-code-model-picker).

Daemon stderr is written to `~/.local/state/llmux/server.log`, respecting `$XDG_STATE_HOME`. A port occupied by a foreign process is an error; llmux never overwrites it.

Upstream transport send failures return a recoverable 502 without marking the account authentication-failed. Subsequent requests can select the same account without restarting the daemon; actual upstream 401s retain the refresh/authentication-failure handling. The 502, the dashboard and `server.log` name the reason, how much of the request was uploaded, and after how long:

```
transient upstream error: error sending request for url (https://api.anthropic.com/v1/messages?beta=true): client error (SendRequest): connection error: Connection reset by peer (os error 54) (1312 of 4096 KB uploaded, 37.2 s after the start)
```

An answer that breaks off in the middle is in `server.log` as `upstream broke off in the middle of an answer`. On a slow line, such as a phone hotspot, see [Uploads on a slow line](#uploads-on-a-slow-line).

Manual shell wiring:

```bash
eval "$(llmux env)"
claude
```

Per-agent models: a `.claude/agents/<name>.md` file with `model: gpt-6-astra[1m]` or `model: grok-4.7` runs as a native Claude Code subagent and is routed by llmux like any request; see [multi-model agents](multi-model-agents.md).

### Claude conversations send only what is new

Claude Code sends the whole conversation on every turn, often several megabytes. llmux passes on only the new messages and
lets the API keep the rest for the next turn ([message threads](https://platform.claude.com/docs/en/build-with-claude/message-threads)).
You do not have to do anything, and Claude Code notices nothing. Price, limits and prompt caching stay the same.

- **What you gain:** the first words come sooner, the more so the longer the conversation and the slower your upload. A 4.8 MB
  conversation started answering after 1.0 s instead of 2.5 s on a 300 Mbit/s line, and after 0.8 s instead of 4.9 s at
  20 Mbit/s. For a 1.2 MB one it was 0.9 s instead of 1.0 s, and 0.8 s instead of 1.7 s. The model's own time does not
  change.
- **When everything is sent again:** the first turn, after a pause of more than five minutes, after `/compact`, a change of
  model, effort or tools, an edited history, a switch to another account, and after a daemon restart. A turn that broke off on
  the way is not sent whole, unless the API says that it had arrived.
- **What the API keeps:** the conversation, in memory and encrypted, for at most an hour after its last use.
- **If the API refuses a thread,** llmux sends the client's own request before the client sees anything.
- **Who gets it:** Claude subscription logins on Anthropic's own API. `proxy.claude_threads` can include API keys and other
  servers, or turn it off ([configuration](configuration.md#claude-message-threads)). Codex, Grok, Gemini and OpenRouter
  requests are not affected.
- **Is it working?** `llmux status --json` has `claude_threads`: turns that went out as new messages only (`continued`) and
  whole (`sent_whole`), how often the API refused (`refused`), and the bytes the client sent and llmux passed on, since the
  daemon started. Conversations under 32 KB and side questions are not counted.

The raw viewer shows both: the client's request, and as the upstream request what llmux sent.

### Uploads on a slow line

On a slow line, such as a phone hotspot, llmux keeps the uploads small and lets the important ones go first.

- **Progress lines of background agents** ("Reading `auth.rs`") carry the agent's last steps instead of its whole conversation. Claude
  Code asks for one every half minute for each agent, and behind any address but Anthropic's own it sends everything, often more
  than 5 MB. The line may be worded differently; it comes sooner and reads far fewer tokens. To get no such lines at all, set
  `CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES=1` for Claude Code.
- **A turn that broke off** is sent again as new messages only, not as the whole conversation.
- **Requests to Codex** are compressed, as the Codex CLI does it: 2.6 times smaller on two days of real requests. Only for OpenAI's
  own address; another `codex.upstream` gets them plain. The raw viewer shows the request before that.
- **When the line is full,** requests of 256 KB or more wait for their turn. llmux sees that from the server taking longer to
  confirm what it got. On a fast line hardly anybody waits. A conversation that you follow goes before agents in the background, and
  safety checks never wait. After more than a second, `server.log` has a line `large request waited for its turn on a full line`,
  or `client left while its large request waited for its turn`, with the time and the size.
- **When llmux gives up:** 120 seconds after the last sign of life, in either direction (`proxy.forward_idle_timeout_secs`).
  A slow upload that still moves is not cut. The wait for a turn has no limit in llmux, but the client may have one.

Claude through the Agent SDK bridge is not part of this.

### Running Codex through llmux

`llmux run --codex` launches the installed Codex CLI with a session-only Responses
provider and temporary llmux model catalog. For example:

```sh
llmux run --codex -- exec -m haiku 'Run the tests'
```

Local readiness/version handling and `--force` match the Claude launcher; remote
mode targets the configured daemon without starting or restarting a local one.
Arguments after `--`, working directory and exit/signal status pass through.
When the launcher injects a picker, it sets `x-llmux-codex-windows` on the session-only
llmux provider. The header lists curated picker ids and windows, including bounded overrides
from [Codex settings](models.md#codex-model-picker), not credentials, profile names or
prompts. The daemon uses the matching entry for [session estimates](web-dashboard.md#numbers)
only and does not forward it upstream. No injected picker means no launcher hint.
Claude-through-Codex needs Node.js 18+ and npm on the daemon host; the pinned SDK
installs lazily from embedded assets. Caller tools execute in Codex. See the
[frontend guide](codex-frontend/README.md), [model picker](models.md#codex-model-picker)
and [SDK account-error lifecycle](provider-compatibility.md#claude-agent-sdk-account-errors).
For manual environment wiring:

`env --codex` is on stable since v0.2.25 (see [release availability](#release-availability)).

```sh
llmux env --codex          # inspect exports and the commented Codex command
# Apply the exports to this shell:
eval "$(llmux env --codex)"
# Run the `codex -c ...` command printed above, adding --model as needed.
```

This prints `OPENAI_BASE_URL` (the selected endpoint plus `/v1`) and
`OPENAI_API_KEY` (that endpoint's llmux key). Values are shell-quoted for POSIX
shells such as bash and zsh. The commented command selects the `llmux_env`
Responses provider with `env_key="OPENAI_API_KEY"` and
`requires_openai_auth=false`; **exports alone do not override an existing
Codex ChatGPT login or selected provider/profile**. For `codex exec`, place
`exec` immediately after `codex`, before the printed `-c` overrides.
The printed provider URL is fixed to the selected endpoint at generation time;
regenerate the command when changing endpoints.

`--remote` and `remote.host` select the remote URL and `remote.api_key`; local
mode uses `proxy.port` and `proxy.api_key`. A missing or empty selected key
fails before emitting exports, so an inherited OpenAI key cannot be reused by
accident. As with plain `env`, local config initialization can create its admin
key. The command does not launch a client or daemon, fetch the model catalog,
or write Codex configuration/login files; `llmux run --codex` handles startup
and the model picker. Output contains the selected key: treat it as a secret.
Plain `llmux env` continues to emit Claude Code exports.

### Running the Antigravity CLI through llmux

`llmux run --agy` launches the installed Antigravity CLI (`agy` ≥ 1.5.4) in its
LLM-gateway mode against the daemon's Gemini API ingress (`/v1beta/models/…`, #316).
For example:

```sh
llmux run --agy
llmux run --agy -- -p 'Explain this repository' --model claude-opus-5-5
```

It sets `AGY_LLM_GATEWAY_URL`, `AGY_LLM_GATEWAY_WIRE_PROTOCOL=genai`, the endpoint's
key (`AGY_LLM_GATEWAY_API_KEY`, only when it has one) and the subagent tiers (on the
model the session starts on: your `--model`, else `agy.default_model`), removes
the variables that select another agy backend (`GEMINI_API_KEY`, `CLOUD_CODE_URL`, …)
or replace discovery (`AGY_LLM_GATEWAY_MODELS`), and passes `--model <agy.default_model>`
unless the arguments name a model or a subcommand. agy reads its model picker from the
daemon (`GET /v1beta/models`). No agy file or sign-in is touched. agy refuses plain
http to a non-loopback host, so with `--remote` the launcher (and `env --agy`) fails
early unless the remote is reached through a loopback tunnel. `llmux env --agy` prints
the same exports, an `unset` line, and the `agy --model …` command. See the
[agy frontend guide](agy-frontend/README.md).

## Multi-tenant client keys

One llmux server can serve several machines, each with its OWN issued key, so
usage is recorded per tenant (name + email) instead of one anonymous pool.

- Issue on the server: `llmux key new --name z-macbook --email z@2lab.ai`.
  The plaintext (`lmk-…`) is shown once; only its SHA-256 digest is stored.
- On each client PC, point llmux at the server in `~/.config/llmux.json`:
  `{ "remote": { "host": "<server>", "api_key": "lmk-…" } }` — `llmux run`
  then works unchanged and every request is attributed to that key.
- Authorization is two-axis: the key decides the *tenant* (attribution), its
  role decides the *scope*. Plain `default` keys reach the data plane
  (`/v1/*`, `/models`) and one read of their own, `GET /llmux/me` — the pools
  the key walks ([Your own pools](#your-own-pools-llmux-me)); `admin` keys (and
  the config's own `proxy.api_key`) also unlock the rest of the `/llmux/*`
  control plane — key management, account mutation, dashboard/status
  reads. Loopback is NOT a privilege: control
  calls need an appropriate credential even from localhost (the local CLI presents
  `proxy.api_key` automatically). Keyless requests are loopback-only and are
  metered as the `local` tenant; keyless remote is refused. Every `/llmux/*`
  answer except `/llmux/models` — refusals included — carries
  `Cache-Control: no-store` and `Vary: x-api-key, authorization`, so a cache
  in front of the daemon never replays one credential's answer to another.
- With `llmux key new --name laptop --account-manager` or
  `llmux key role laptop account-manager`, the key also gets a scoped
  dashboard, provider sign-in, pause/resume, removal, subscription assignment
  and key pool order. `llmux key role laptop default` removes this grant. The
  secret, attribution and model routing stay intact. Full administrator
  credentials cannot be granted or edited through this role selector.
  See [remote subscriptions](llmux-islands.md#remote-daemon).
- `suspend`/`remove`/`rotate` bite on the next request without a restart
  (the daemon keeps a live key registry; disk and memory update together).
- After `rotate`, a client on the daemon's own machine that still sends the
  old secret to the Anthropic endpoint (`/v1/messages`) keeps being metered
  to the same key for 7 days, instead of to `local` — a request with no key
  is served there anyway, so this grants no access; it keeps a session
  started before the rotation, or a second process with its own copy of the
  secret, in that person's history. Everywhere else the old secret gets 401
  `Invalid proxy API key: this client key was rotated — use the new key`:
  from any other machine, on the OpenAI and Gemini endpoints (which refuse
  any unknown key, even locally), and on the `/llmux/*` control plane (an old
  admin secret never keeps admin scope). After 7 days the old secret is an
  unknown key again. The config keeps the digests of a key's last 8 old
  secrets with their rotation time (`client_keys[].retired_digests`).
  `llmux key list`, `GET /llmux/keys` and the dashboard document
  (`client_keys[].retired_secret` = `{requests, last_ms}`, counted since the
  daemon started) report requests that sent an old secret, and the daemon
  logs a warning on the first one; give that client the new key.
  The last active admin credential can never be suspended or revoked —
  recovery from a lost admin key is editing the config on the server host.
- HTTP surface (admin): `GET /llmux/keys`, `POST /llmux/keys/new`,
  `POST /llmux/keys/suspend` `{id, suspended}`, `POST /llmux/keys/remove`
  `{id}`, `POST /llmux/keys/rotate` `{id}`, and the key's pool order
  `POST /llmux/keys/pools` `{id, pools}` ([Subscription pools](#subscription-pools)).
- The dashboard's Usage screen, split by client key (`K` from Home), is the
  admin view: every issued key by name with its state, requests, failures,
  tokens and cost at API prices, and under each key its models. The secret is
  never shown. Requests without a key count under `local`, so every request
  is accounted for.
  History persisted before multi-tenant keys shows as the `unknown` tenant —
  it is never folded into a live bucket.

### Keys usage: windows, model filter, durable history

The client-key table on the Usage screen (`K` from Home, or `s` until `by client
key`) comes from a durable per-tenant store, not from
the in-memory activity fold, so they survive restarts and can be narrowed:

| Key | Effect |
|---|---|
| `w` | Cycle the window: `all` → `1h` → `24h` → `7d` → `14d` → `30d` → `90d` → `all`. Each window is the exact closed interval `[now − duration, now]`; future-stamped rows are never counted. |
| `f` | Multi-select the models observed in the current window — `↑/↓` (or `j`/`k`) move, `Space` toggles, `a` selects all, `c` clears, `/` starts a type-to-filter (fuzzy, matched letters highlighted; letters are picker keys until then — while it is open they type, `Esc` or `Backspace` on an empty filter closes it), `Enter` applies, `Esc` cancels. `k of n selected` counts every model and says how many the filter hides. No selection = every model. The offered list is the window's models, never narrowed by the filter already applied, so a selection can be changed and not just narrowed; opened while the query is still loading, it fills in when the answer lands (checks and the cursor row kept). The popup is sized to its rows, and the footer bar lists the picker's keys while it is open. |
| `↑/↓`, `PgUp/PgDn`, `Home/End` | Scroll every row, key rows and their model rows alike; `End` stops on the last full page. The mouse wheel scrolls too, and when the rows overflow a scrollbar on the panel's right border shows where you are: click the track to jump, drag the thumb to scroll. |

The numbers are read again every 30 seconds while the table is open.

On a narrow terminal the table sheds its widest, lowest-value columns (the
`used` span first, then `kind`/`state`/`ok/err`) so the name column and the
`└ group/model` labels stay readable down to 80 columns.

The title always states the active question (`window 24h · 2 model(s) · N
requests`). A pending query says `loading…`, with a band of light passing
across it, and a failed one says why — a filtered or failed view is never
redrawn as unfiltered data or as zeros.
With explicit models selected, requests that failed before routing (no model
attributed) drop out; under `all models` they stay, so the admin view still
accounts for every observed completion.

- **Where it lives.** `~/.config/llmux/usage.sqlite3` for a stable/dev build,
  `~/.config/llmux-preview/usage.sqlite3` for a preview build (the two
  channels never share history). With `$LLMUX_CONFIG` pointing elsewhere the
  store moves to a sibling directory named after that config file
  (`/tmp/x/alt.json` → `/tmp/x/alt/usage.sqlite3`). File `0600`, directory
  `0700`. It holds request METADATA only — when, tenant, group, model,
  status, token counts — never prompts, responses, or credentials.
- **Legacy history.** On startup the daemon imports the existing
  `activity.jsonl` prefix in chunks. The first upgrade to coverage tracking
  checks that prefix again, even if an older daemon reached the end. It saves
  a separate offset and source identity with each chunk. Restarts resume the
  check without duplicating requests. The JSONL log is
  NOT deleted or replaced — the Requests, Speed and Usage screens keep
  using it. Rotation is detected by the source's file id AND its
  head bytes, so a replaced or truncated-and-refilled log is re-read instead of
  silently resumed at a stale offset.
- **Migrating a large history.** The import runs in chunks and releases the
  store between them, so a multi-hundred-megabyte `activity.jsonl` never blocks
  live metering or admin queries. While it runs, every answer is partial by
  construction and the panel title says `importing history N%` (the API carries
  `health.importing` / `health.import_pct`). A failed import is counted in
  `health.errors` / `health.last_error`, so an incomplete history can never
  quietly read as a complete one.
- **Sub-inferences.** An advisor call, compaction or declined fallback
  attempt a request reported in `usage.iterations` is stored as its own row
  under its own model with `requests = 0`: its tokens and cost count toward
  the tenant and that model, the request counts stay unchanged. The store
  gained the `requests` column in schema v2 (2026-11-11); a daemon migrates an
  older store in place on open, and the daily archive lines carry it.
  **Downgrade:** an older binary still opens a v2 store and writes to it, but
  it counts sub-usage rows as requests and rewrites `schema_version` back to
  `1` (the next current daemon sets it to `2` again); a day it archives in the
  old line format (no `requests`) is exported again by a current binary.
  Moving the store to PostgreSQL needs the `requests` column — see
  [dbms-migration.md](dbms-migration.md).
  **Agent SDK ingress** (Claude through `llmux run --codex`): the bridge
  forwards advisor and compaction sub-inferences, but not billed declined
  fallback attempts, and a turn a fallback model served there stays under the
  requested model.
- **Cache-write TTLs and web searches.** Each row also stores the
  extended-TTL part of its cache writes (`cache_creation_extended`: Claude
  1-hour, OpenAI 12-hour) and its web searches on the provider's servers
  (`web_search_requests`), so a tenant's cost is priced like its requests
  (#278). Schema v3 (2026-11-11) adds both columns with default 0 — older
  rows price exactly as before — in place on open; the daily archive lines
  carry them (0 for a store that predates them).
  **Downgrade:** an older (v2) binary still opens a v3 store and writes to it:
  its inserts leave both columns at 0, so its rows price every write at the
  short-TTL rate with no search fee, and it rewrites `schema_version` back to
  `2` (the next current daemon sets it to `3` again); a day it archives in its
  older line format is exported again by a current binary. During a rolling
  restart, while a format-2 and a format-3 daemon both run the daily export,
  each regenerates the days the other exported (a new archive generation each
  time) until the old daemon exits.
- **Price classes.** Each row also stores its price class (`price_class`:
  compact JSON such as `{"long_context":true}` or `{"fast":true}`, `''` for
  the standard class), resolved when the request was recorded, and the
  window query keeps each cell's non-standard classes apart, so a tenant's
  cost is priced like its requests (#278; see
  [models.md](models.md#per-request-price-classes)). Schema v4 (2026-11-12)
  adds the column with default `''` — older rows are the standard class and
  price exactly as before — in place on open; the daily archive lines carry
  it (export format 4; `''` for a store that predates it).
  **Downgrade:** an older (v3) binary still opens a v4 store and writes to it:
  its inserts leave `price_class` at `''`, so its rows are the standard class;
  its queries ignore the column and price every cell, the v4 rows' long
  context and Fast tokens included, at the standard rates (as that binary
  prices everything); and it rewrites `schema_version` back to `3` (the next
  current daemon sets it to `4` again). A day it archives in the format-3 line
  shape is exported again by a current binary.
- **Price coverage.** The dashboard `client_usage`, `tenant_usage` and tenant
  model cells, and the filtered keys endpoint, return `cost_usd` and `priced`.
  If `priced` is false, the amount is only a subtotal. For example, a $4
  input-only row and a $1 output-only row total `$5.00+`, not a complete $5:
  each request still lacks a measurement. Selecting a model recomputes
  coverage over just its rows. Free token counting needs no inference rate.
  `missing.input` and `missing.output` on each key and model identify gaps
  independently of the dollar amount. In the client-key table a missing output
  reads `—`; if a second request contributes 10 output tokens it reads `10+`.
  New v4 rows record gaps such as `"missing":{"output":true}` and mark a
  measured zero on either side with `"explicit_zeros":true` in `price_class`
  when neither counter is missing. Older readers ignore these fields. Invalid
  price metadata fails the query rather than silently substituting standard rates.
- **Older zeros.** Earlier daemons substituted zero for each absent counter.
  On an inference without coverage markers, zero input and zero output are
  each unconfirmed. A record of 10,000 input and zero output keeps its input
  charge as a subtotal, even if another request has measured output. Cache
  charges and searches also keep their value but do not prove a zero was
  measured. The importer can recover a free count, a rejection before
  routing or missing usage from matching activity. It checks the event key,
  timestamp, tenant, provider, model, status, counters, request count and
  original class. It changes only coverage metadata on matching rows.
  A `missing` flag anywhere in a saved request identifies a writer that
  tracked each side, including sub-inferences. A price alone does not.
  Earlier builds also left some real zeros unmarked. Without evidence,
  those zeros stay unconfirmed, including in SQLite without the original log.
  The counters and any saved request quote remain unchanged.
- **Coverage caveat.** Rows come from the same best-effort activity-event
  stream the dashboard folds (`try_send`, dropped on a full channel). This is
  faithful metering of observed completions, not an independent billing
  ledger. Write failures are counted and surfaced instead of being swallowed.
- **HTTP surface (admin):** `GET /llmux/keys/usage?window=<all|1h|24h|7d|14d|30d|90d>&models=<a,b,c>`
  — `models` is one comma-separated, percent-encoded parameter; absent means
  every model. An unknown window is a `400`. The answer carries the applied
  `window`/`models`, the window's `available_models`, `from_ms`/`to_ms`, the
  matched `rows`, per-tenant totals with their priced per-model cells, and
  the store's `health` (`written`/`dropped`/`errors`/`last_error`/`importing`/
  `import_pct`). The
  attach-mode dashboard renders exactly this document, so local and remote
  show identical rows.

## Subscription pools

A subscription can be lent to one client key, or put in a named pool that several keys list; every key walks its own pool, then its extra pools, then `shared` ([schedulers](schedulers.md#pools), config keys in [configuration](configuration.md#subscription-pools)). Every write below needs an admin credential, is checked against the config on disk, and is applied to the running daemon at once — no restart. A refused write is a `400` with the reason in `error.message` and leaves the config file untouched; a failed config write is a `500` and changes nothing live.

CLI (works with `--remote` like `llmux key`):

```
llmux pool assign alice@example.com key:z           # lend to the key named z (or key:<key id>)
llmux pool assign alice@example.com key:z --until reset
llmux pool assign alice@example.com global          # back to global use (alias of shared)
llmux pool new lent --mode round-robin              # named pool; no --mode = mode: follows scheduler
llmux pool mode key:z round-robin                   # z's own pool rotates; shared keeps scheduler.mode
llmux pool mode key:z follow                        # back to the scheduler's mode
llmux key pools z lent                              # z walks key:<z>, lent, shared
llmux pool default lent                             # keys without their own order: lent, shared
llmux pool list
llmux pool rm lent
```

`key:<name>` must match exactly one live key (an id always wins); `pool new` on an existing pool replaces its mode, and without `--mode` the pool follows the scheduler's mode again (`mode: follows scheduler`). `pool mode` does the same for a named pool or a key's own pool; `shared` always follows `scheduler.mode` and is refused.

In the dashboard, `d` on the Accounts screen (or **Only for** in an account's menu) opens the list of who it can serve: everybody, every live key by name, then the named pools, with the current one marked. `Enter` assigns it, `u` assigns it until its next weekly reset (`until: "reset"`), `Esc` changes nothing. A refusal by the daemon is shown and the list stays open.

HTTP (admin):

| Endpoint | Body | `entry` in the `200 {ok: true, entry}` answer |
|---|---|---|
| `POST /llmux/pools/assign` | `{account, pool, until?}` — `pool` is `shared`, `key:<live key id>` or a named pool; `until` is `"reset"` or epoch seconds in the future, at most 30 days ahead, and is refused with `shared` | `{account, pool, until?, until_source?}`. `"reset"` is resolved at once to the account's weekly reset minus one hour when it has a 7-day reading (stored as `until` with `until_source: "reset"`); with no reading only `until_source: "reset"` is stored. `shared` removes the account's entry. From the end time the subscription is refused at once (`blocked: "loan ended"`); the next evaluation tick (at most a minute) removes its entry and adds it to `paused_accounts`, so it is back in `shared`, paused until resumed. A pending `until_source: "reset"` is resolved by that tick from the first 7-day reading whose reset is still ahead and stored; later readings never move it. A failed write is retried on the next tick, and the subscription stays refused meanwhile. |
| `POST /llmux/pools` | `{name, mode?}` — kebab-case, at most 32 characters, not `shared`, `global` or `key:…`; `mode` is `default` or `round-robin`, absent = follow the scheduler's mode | `{name, mode, created}` |
| `POST /llmux/pools/mode` | `{pool, mode}` — `pool` is a named pool or `key:<live key id>` (`shared` is refused: it follows `scheduler.mode`); `mode` is `default`, `round-robin`, or `null` = follow the scheduler's mode | `{pool, mode}`. A key pool's mode is stored as `pools["key:<id>"]` and dropped when the key is revoked. |
| `POST /llmux/pools/remove` | `{name}` — refused while an account is in the pool, a key's order lists it, or the default order lists it | `{name, removed: true}` |
| `POST /llmux/pools/default` | `{pools: [...]}` — existing named pools; `[]` clears | `{default_pools}`, as stored: `shared` and repeats dropped |
| `POST /llmux/keys/pools` | `{id, pools}` — a live (not revoked) key; existing named pools. `[]` = no extra pools; `null` or absent = remove the key's order so it follows the default order | `{id, pools}`, as stored (`[shared, lent]` → `[lent]`) |

Reads:

- `GET /llmux/status`, per account: `pool` (`shared`, `key:<id>` or a named pool), `pool_label` (`global`, the key's name — its id when the key is gone — or the pool's name) and `pool_until` (when the loan ends, epoch seconds; `null` without an end time). Top level: `current_by_lane` — every lane's current account, keyed `<group>/<pool>` (`"claude/shared"`, `"claude/key:k-1a2b3c4d"`); `current` and `current_by_group` stay the `shared` lane, the global current. `pools` — `shared`, every named pool, then each key pool with a member or a mode of its own, as `{name, mode, members}` (`mode` `null` = the scheduler's mode); `default_pools`.
- `GET /llmux/dashboard` carries the same: `pool`, `pool_label`, `pool_until` on each account, `current_by_lane` and `pools` at the top level (each omitted by a daemon from before pools; a reader then takes every subscription as `shared`). Its `scheduler.next_in_line` names the next account of the `shared` lane only.
- The `accounts` array of both documents lists the `shared` subscriptions in the usual selection order (current accounts first, then eligible by rank, then blocked), then one block per other pool with a member — per backend group, in pool order — each led by the account that pool's selector would serve now, in that pool's own mode (`round-robin` rotates in roster order). Without pools the order is exactly as before.
- `GET /llmux/keys`: each key's `pools` — its extra pools in order, `[]` for none, `null` when it follows the default order.

Where you see it:

- **Accounts screen:** the `only for` column names the key or the pool a subscription is set aside for, with the end time while the loan has one. The column is there while some subscription is set aside.
- **Requests screen:** a loan that ends leaves the note `loan ended: <account> left Z; paused, back in global`, and the daemon log the line `pool lend ended`.
- **`llmux status`:** each account line ends its state with `pool global`, `pool Z`, or `pool Z until 12/11 09:00` (local time).
- **`R` reload (local TUI):** re-reads the config and applies pool membership, the pause set and the ceilings along with the roster, as a daemon-side change does.
- Each change logs one info line, e.g. `pool assigned account=… pool=key:k-1a2b3c4d until=1797033600`.

Where the serving pool is recorded: a request served from a pool carries `pool` (`shared`, `key:<id>` or a named pool) on its `activity.jsonl` line, in its raw-io record and on the daemon's `routing:` log line. It is absent when no subscription served the request, and older lines load unchanged.

Revoking a key (`llmux key remove`) returns its subscriptions to `shared` and drops its order and its pool's mode in the same write; suspending it keeps them. A loan-end tick with nothing to change writes nothing; a loan whose account is no longer in the config file is logged once (`pool loan end not written`) and stays refused; a loan the file no longer holds (edited by hand, or by an older binary) is applied from the file without a write. Removing an account drops its pool assignment, pause and ceilings.

**Older binaries:** a binary from before pools ignores the pool keys in the config and drops them the next time it writes the config; after a downgrade every subscription serves from `shared`.

### Your own pools (`llmux me`)

Any key can see the pools it walks and the subscriptions in them: `GET /llmux/me` is the one `/llmux/*` read that needs no admin credential. `llmux me` prints it with the key the CLI already sends — `remote.api_key` in remote mode, `proxy.api_key` locally (the daemon's own admin key, so a local run shows account names).

```
$ llmux me
key: Z (k-1a2b3c4d)
pools, in the order your requests try them:
  1. Z  (mode: default)
     ► claude #1  active        max20  used 42%  reset in 2d3h  until 12/11 09:00
       claude #2  login failed
  2. lent  (mode: round-robin)
       no subscriptions
  3. global  (mode: default)
       codex #1   ready         pro  used 0%  reset in 10m00s
last served: 12/14 10:03 · claude · 1. Z · claude #1
```

`►` marks the subscription its lane is using now; times are local; the last-served line names the pool by its number in the list, so two pools with the same label stay apart.

`GET /llmux/me` answers `200` with `{key, order, last_served}`, marked `Cache-Control: no-store` and `Vary: x-api-key, authorization` so no cache keeps one key's view:

| Field | Meaning |
|---|---|
| `key` | `{id, name}` of the caller; the daemon's `proxy.api_key` is `{"id": "legacy", "name": "legacy"}` |
| `order[]` | The pools the key walks, in walk order — its own pool (`key:<id>`), its extra pools or the default order, then `shared` — each `{pool, label, mode, members}`. `label` is the pool's label as in `/llmux/status` (`global`, the key's name, the pool's name); `mode` is the mode the pool selects in (its own, else `scheduler.mode`) |
| `members[]` | The pool's subscriptions, grouped by backend group, config order within a group: `label`, `group`, `plan` (short plan label, `null` when not known), `used` (weekly used fraction 0–1, `null` without a reading, `0` once the window has reset), `resets_at` (epoch seconds, `null` without a reset ahead), `state`, `current` (the subscription its lane is using), `until` (when the loan ends, epoch seconds, or `null`) |
| `last_served` | The key's most recent request that a subscription served since the daemon started (status below 400) — `{at, group, pool, pool_label, member}`, `at` in epoch seconds, `pool` the pool's id — or `null`. For a default key, `pool`, `pool_label` and `member` are `null` once that pool is no longer in its order, and `member` is `null` when the subscription under that name now belongs to another backend group |

`state` is `ready`, `active`, `paused` (paused, or held by save mode), `cooling down`, `loan ended`, `login failed`, `spent` (over its weekly ceiling) or `stale` (usage too old to trust).

What each credential sees:

- **A default key:** its own walk order only — no other key's pool or name, no account name, no email. A subscription reads `<group> #<n>`, `n` its position in that pool's list as shown (`claude #2`). `last_served.member` uses the same label, and is `null` when that subscription has since left the pool. `plan` is shown only as a known plan word (`max20`, `max5`, `pro`, `team`, `plus`, …), otherwise `null`.
- **Names the key holder does see:** its own key name and the names of the pools in its order, both chosen by the operator — name pools with that in mind.
- **An admin key or `proxy.api_key`:** the same view with account names as labels. `proxy.api_key` walks the default order, then `shared`.
- **No key, or a key the daemon does not know, from the daemon's own machine:** `403` — there is no key to describe. A revoked, suspended or rotated-out key gets `401`.
- Beyond the self view, model catalog and explicitly delegated subscription operations, `/llmux/` requires an administrator. A default key gets `403` on `/llmux/status`, `/llmux/keys`, `POST /llmux/me` and any `/llmux/me/…` path; an admin gets `405` for that `POST` and `404` under `/llmux/me/`.

## Daemon and dashboard

The [web console](web-dashboard.md) is a separate Node service installed
[from source](../webui/README.md) alongside the daemon. It is not started by
`llmux dashboard`. Members see the team task list. Account managers can also
connect and assign subscriptions. Administrators can inspect requests, usage
and logs, change the [settings](#settings) and
manage web grants. A web role never issues a client key. After a proxy port
change, restart the daemon separately and update the service's `LLMUX_URL`.

Only one process can own port 3456 — normally the background daemon created by `llmux run`. To inspect it:

- `history_loading` in the dashboard document is `true` from the start of the daemon until its old requests are read or the read failed: totals, costs and speeds are too low until then. An older daemon does not send it.
- `llmux dashboard` polls `GET /llmux/dashboard` once a second and draws the same screens as `llmux server` does in its own terminal. Each poll transfers only what changed since the last one, compressed: about 1 KB instead of the whole document (2 MB on a busy daemon). The first poll, and any poll after the daemon restarted, transfers the whole document compressed. An older daemon, or an older client, exchanges the whole document as before. When the connection drops, the top row says so and how old the screen is, and the dashboard keeps trying. Until the first document arrives the screen shows a spinner and how long it has been trying — `⠋ connecting to daemon — retrying… (42s) - q quit`; `q` quits. With `LLMUX_REDUCED_MOTION` set to any non-empty value that spinner holds still and its label is plain bold (the count still runs).
- `llmux server`, when a llmux daemon already owns the port, prints `daemon already running (pid N) — attaching…` and enters attach mode instead of failing with `Address already in use`.
- A foreign process on the port remains a clean error and is never overwritten.

Both full attach paths read `GET /llmux/dashboard`. Full dashboard data needs an admin credential. The account manager projection has only subscriptions and pool targets. For full access, the local CLI presents `proxy.api_key` automatically, and a remote client needs an admin-scope issued key or the daemon's `proxy.api_key`. What an attached dashboard changes (accounts, pools, settings, quota readings) go through the same `/llmux/*` control plane with that credential; attach mode never binds the port or starts a daemon.

## Demo, recording, and privacy modes

Recording a demo or sharing your screen? Set `LLMUX_DEMO_MODE=1` and the dashboard, status, and logs show **stable fake emails** in place of your real account names. Config writes are suppressed so the aliases never touch disk.

The Islands app has the same masking via `--demo` or `LLMUX_ISLANDS_DEMO=1`; it also opens and holds the notch panel open for recording.

For persistent masking, `email_anonymous` in the config masks every email surface — TUI render and Islands mosaic — and can be flipped live from the Islands ☰ menu or `POST /llmux/settings`.

Demo GIFs are attached to a release only when the recorders in `demo/` are run for that release; v0.2.24 and v0.2.25 have none. In-repo captures live in [`screenshots/`](../screenshots/) — `llmux-islands-workspace.png` (2026-10-08, preview UI, demo data) and the 2026-07 recordings.

- **CLI / TUI** — [`demo/llmux.tape`](../demo/llmux.tape) (vhs) → release asset `llmux-demo.gif`
- **Islands app** — `--demo` capture → release asset `llmux-islands-demo.gif`

Recorders live in [`demo/`](../demo/): `record-cli.sh`, `record-islands.sh`, and `record-all.sh` (records both + `gh release upload`). The app capture needs a one-time macOS **Screen Recording** grant for the terminal you run it from.

## Configuration

Config lives at `~/.config/llmux.json` by default, respects `$XDG_CONFIG_HOME`, and can be overridden with `$LLMUX_CONFIG`. File mode is `0600`. Writes are atomic read-merge-write so the server and CLI can update concurrently.

See [configuration.md](configuration.md) for the full config reference.

```json
{
  "version": 1,
  "proxy": { "port": 3456, "api_key": "lm-..." },
  "upstream": "https://api.anthropic.com",
  "scheduler": {
    "seven_day_max": 0.99,
    "usage_poll_secs": 300,
    "usage_max_age_secs": 600,
    "refresh_ahead_secs": 25200
  },
  "routing": {
    "enabled": true,
    "claude_models": [],
    "codex_models": [],
    "default_group": "claude",
    "on_empty_group": "error"
  },
  "codex": {
    "default_model": "gpt-5.6-sol",
    "fast": false
  },
  "accounts": [
    {
      "name": "user@example.com",
      "type": "oauth",
      "account_uuid": "...",
      "access_token": "<oauth-access-token>",
      "refresh_token": "<oauth-refresh-token>",
      "expires_at_ms": 1774384968427
    }
  ]
}
```

Scheduler knobs:

| Key | Default | Meaning |
|---|---:|---|
| `seven_day_max` | `0.99` | Max 7-day utilization before an account is ineligible. |
| `usage_poll_secs` | `300` | Per-account OAuth usage poll interval. |
| `usage_max_age_secs` | `600` | Usage older than this is stale; stale accounts are skipped unless all are stale. |
| `refresh_ahead_secs` | `25200` | Background refresh threshold; default 7 hours before token expiry. [What a refresh does](#account-authentication-and-usage-history-preview). |

Codex request-shaping is also settable live from the dashboard's Codex group: `default_model` (the model slug sent upstream, default `gpt-5.6-sol`), `fast` (sends `service_tier: "priority"` when `true`), and `reasoning_effort` (`none`|`minimal`|`low`|`medium`|`high`|`xhigh`|`max`, plus `ultra` on `gpt-6.3-astra`, `gpt-6.2-sol`/`-astra`, `gpt-6.1-sol`/`-terra`, `gpt-6-astra`, `gpt-6-sol` and `gpt-5.6-sol`/`-terra`, and `persistent` on `gpt-6.3-astra`; `max`/`ultra` clamp to `xhigh` below the gpt-5.6 family; omitted by default). A client that cannot send an effort in the body names it per request with the `x-llmux-effort` header ([persistent effort](provider-compatibility.md#codex-persistent-effort)). Grok request-shaping is the same minus `fast` (xAI has no service tier): `default_model` (default `grok-4.7`) and `reasoning_effort` (`none`|`low`|`medium`|`high`|`xhigh`, clamped per model at request time; omitted by default). Gemini has no live request-shaping: its keys are config-file only, and the thinking level is part of the model id, chosen by the client effort on a bare Gemini 4 id ([configuration](configuration.md#gemini-backend)).

Accounts are `oauth` (Claude subscription), `apikey` (Anthropic API key), `codex` (ChatGPT/Codex subscription token), `grok` (xAI subscription token), `openrouter` (an `sk-or-v1-…` API key), or `gemini` (Google Antigravity subscription, named `gemini:<email>`). Claude accounts dedupe by `account_uuid`; Codex accounts dedupe by `account_id`; Gemini accounts dedupe by email; API keys and OpenRouter accounts dedupe by name. An `lm-...` proxy API key is generated on first run; keyless loopback data-plane access remains available. Explicit malformed, conflicting or invalid OpenAI credentials are rejected even on localhost; control endpoints still require admin authentication.

`email_anonymous` (default `false`) masks account emails on every display surface. The TUI render layer uses the same stable fake-email mapping as demo mode, and llmux Islands pixelizes emails in its Usage panel. The value is served in `GET /llmux/status` and can be flipped live via `POST /llmux/settings {"email_anonymous": true}` or the Islands ☰ toggle. In the raw request viewer the account name is masked; the recorded headers and bodies stay as they were sent.

## Activity feed

Requests received on the OpenAI Responses endpoint have a dark gray activity-row background. Anthropic endpoint requests keep the normal background, including when a Codex model serves them. This follows the incoming endpoint, not the model or account; running, failed, expanded, attached-dashboard, and replayed historical rows keep the same distinction. Older records without endpoint metadata retain the normal background.

The dashboard shows requests on its [Requests screen](#requests).

- **client**: who sent it, by the name of its client key; `local` without one. Blank for history written before keys existed.
- **kind**: what the request was, read once from its body: `user`, `count` (count_tokens), `security`, `compact`, `summary`, `title`, `suggest`, `audit`, `subagent`, `sdk`, `progress` (the 3-5 word line Claude Code asks for every half minute per background agent), and two pings of the harness, `quota` (Claude Code's rate-limit probe, a bare `"quota"` turn with `max_tokens: 1`) and `recap` ("The user stepped away…"). See [system-prompts/families.md](system-prompts/families.md) for the wire fingerprints. A run of `count` requests is one row.
- **conversation**: the title Claude Code gave it, or the first thing the user typed.
- **cost**: worked out once by the daemon, when the request ends, with the configured prices, and kept in `activity.jsonl`. A later price change does not alter it. The sums per model, day and client key are worked out again from the stored tokens at the current prices, so after such a change they can differ from the sum of the requests.

In the documents of `GET /llmux/dashboard` and `GET /llmux/keys/usage`, `cost_usd` is the known part of a cost, `priced: false` says that it is not all of it, and `group_rate: true` that some of it is an estimate. `tokens.missing` names the counts a provider did not report. `price_class.non_inference` marks a request that ran no model.

A request served from a [pool](#subscription-pools) records it as `pool` on its `activity.jsonl` line and raw-io record.

Two request-handling behaviors keep the feed honest at session start:
`HEAD|GET /` (Claude Code's base-URL reachability check) is answered locally
with 200 instead of being forwarded upstream to a guaranteed 404, and a
`quota` probe gets exactly one upstream attempt — no failover sweep across
the pool, no exhaustion park — so a rate-limited moment paints one line, not
one per account.

### Raw-io store

`llmux raw-io` operates the day-partitioned raw-io store on this machine (it
is refused in remote mode). Output is JSON.

| Command | What it does |
| --- | --- |
| `llmux raw-io status` | Hot partitions, archives (with manifests), spool, legacy and trash files, import progress, free space. The daemon's live counters (`spooled`, `lost`) are at `GET /llmux/raw-io/status`. |
| `llmux raw-io import FILE…` | Import `jsonl` or `jsonl.zst` files, read as one stream in the given order. A backup split into byte ranges (`0-N`, `N-end`) therefore imports with the original file's offsets. `--from DAY` / `--to DAY` limit the local days imported. Re-running is safe: rows are deduplicated by source and byte offset, never by content. Pauses below `--min-free-gb` (default 20). |
| `llmux raw-io restore DAY` | Import every archive generation of DAY back into a hot partition. The archive stays. |
| `llmux raw-io archive [--hot-days N]` | Seal past days now (minimum 1, so today and yesterday stay open for a running daemon). |

Every command takes `--store DIR` to work on another store root, for example
to split a backup into day archives on a machine with free space:

```
llmux raw-io import --store /tmp/split raw-io.0-N.jsonl.zst raw-io.N-END.jsonl.zst
llmux raw-io archive --store /tmp/split --hot-days 1
```

Nothing in llmux deletes raw-io data. Archives are never overwritten: a day
that receives rows after it was sealed gets a further generation
(`DAY.1.jsonl.zst`).

### Raw request/response viewer

`Enter` on a request opens a window with its captured payloads (from the raw-io
store; see `raw_io` in [configuration.md](configuration.md)). A request
from a day that is already archived answers "in the DAY archive — run
`llmux raw-io restore DAY`".

- **Tabs follow the wire.** A translated (codex/grok/gemini) exchange, or a
  Claude conversation sent as a message thread, shows all
  four HTTP legs — `Request` (client → llmux) → `Upstream Req` (the rewritten
  request llmux sent: Responses API for codex/grok, the Cloud Code envelope
  for gemini) → `Upstream Resp` (the provider's
  verbatim reply before conversion) → `Response` (what the client
  received). A byte-identity Anthropic passthrough shows the classic 2 tabs
  (client and upstream exchange are the same bytes). Click a
  tab or walk with `←`/`→`/`Tab`/`h`/`l`.

For Claude-through-Codex, the `claude-agent-sdk` upstream legs record the Messages
bridge transport, not the SDK’s private HTTP bytes; only the original client
request is a replayable HTTP request. Raw capture is enabled by default and follows
the configured size/redaction limits.

- **Body.** The general and header sections come first as plain lines,
  then the body — one JSON document pretty-printed and coloured, an SSE
  stream line by line. Long lines (a base64 image, a minified stream) wrap
  at the modal's width with continuation rows under their indent, so
  nothing runs off the right edge and nothing pans sideways; the bottom
  row says `lines 12–40 of 213` (or `17 lines` when it all fits), counted
  in the body's own lines. An 8 MiB line is wrapped once per width, so
  scrolling through it stays fast.
- **Scrolling.** `↑`/`↓`/`j`/`k`, `PgUp`/`PgDn` (the view's height),
  `Home`/`End`, and the wheel scroll. When the lines overflow, a scrollbar
  on the right edge shows where you are: click its track to jump, drag
  its thumb to scroll.
- **Action buttons** (top-right, click or key): `copy` (`c`) puts the
  active tab's raw body on the system clipboard; `copy as curl` (`C`)
  reconstructs a replayable curl for that tab's side of the exchange
  (redacted credential values stay `•••redacted` — substitute your own);
  `copy all` (`a`) copies every leg with section markers; `save` (`s`) /
  `save all` (`S`) write the body / the whole record JSON to `~/Downloads`
  (timestamped). Clipboard uses `pbcopy`/`wl-copy`/`xclip`/`xsel` when
  available, falling back to the OSC 52 terminal escape; the outcome
  is shown on the viewer's last line for 5 seconds. Inside tmux or GNU screen the OSC 52
  escape is wrapped in the multiplexer's passthrough so it reaches your
  terminal (tmux 3.3 or later also needs `set -g allow-passthrough on`).
- `Esc`/`q`/`Enter` closes. What a record does not have reads
  "(not captured)": a field that an older daemon did not store, or the
  provider's headers where they would describe other bytes
  ([when](ai-debugger.md#open-it)). Passthrough records carry no upstream
  half by design.

## Scheduling model

Each account tracks one quota window: the 7-day weekly window (no provider reports a 5-hour window any more; since 2026-11-10 llmux ignores one if it arrives). Anthropic accounts get passive data from upstream response headers plus active OAuth usage polling; Codex accounts ingest `x-codex-*` headers when present; Gemini accounts get one 7-day window from a Cloud Code `fetchAvailableModels` poll. Selection is pure and deterministic over a snapshot, re-evaluated when the current account becomes ineligible and on a 60-second tick — never per request.

1. **Eligibility gate.** Keep accounts with healthy auth, no active 429 park, the weekly window under its threshold, and fresh-enough usage data. A degraded headers-only mode kicks in if every account's usage is stale. While [save mode](schedulers.md#save-mode) is on (`POST /llmux/save-mode`), an account whose weekly window resets after the cutoff is held like a pause and reads `saved · 7d resets in …`.
2. **Score = usable burst now × perishability.** `servable_now = 7d headroom` is what an account can serve before it next gates on its weekly limit. `urgency` ramps up the closer an account is to its 7-day reset, linearly across the week and capped at 4×. So `score = servable_now × urgency` prefers quota that is **about to reset and would otherwise evaporate unused**, but only while it is still usable.
3. **Sticky, with a perishability override.** Stay on the current account while it is eligible — unless another account is clearly worth more, currently 25% above the current score. This protects upstream prompt-cache locality while still burning soon-to-reset quota.
   A conversation on Claude Opus 5.6, Sonnet 5.6 or a Codex model is the exception: inside the serving pool it goes back to the account that holds its reasoning while that account can serve, because the provider drops that reasoning on any other account. See [Conversations kept on their account](schedulers.md#conversations-kept-on-their-account).
4. **Backend grouping.** With routing on by default, only same-group accounts compete and each group keeps its own sticky pick. With routing off, Codex accounts rank last as a cross-group overflow pool.
5. **Exhaustion.** Honor `retry-after` on 429: the account is parked for that long. The park lifts early when the quota comes back: a fresh weekly reading at least 10 points below the previous one, with room left (a limit reset on the provider's site, bought usage), or a reset redeemed through llmux (`llmux accounts reset`, `R` in the accounts overlay). Room alone does not lift it — a park the weekly gauge cannot explain (a shorter provider limit) runs its course. Claude, Grok and Gemini accounts are re-read in the background; a Codex account is re-read on `f` / `llmux accounts refresh` or a switch. If every account is exhausted, return 429 with the soonest window reset as `retry-after`.

The full derivation, edge cases, and the wasted-quota simulation that validates this policy live in [`.prd/09-scheduler-perishability.md`](../.prd/09-scheduler-perishability.md).

## Model routing

By default (`routing.enabled = true`) the request's `model` selects the backend **group**:

- **claude group** — `oauth` + `apikey` accounts; models `claude-*`, `opus`, `sonnet`, `haiku`, `fable-5`.
- **codex group** — `codex` accounts; models `gpt-*`, `codex`, `o1`/`o3`/`o4`.
- **grok group** — `grok` accounts; models `grok`, `grok-*`.
- **openrouter group** — `openrouter` accounts; models `or-*`, a bare `or`, and `openrouter/*`.
- **gemini group** — `gemini` accounts; models `gemini`, `gemini-*`, and the bare `argon`, `neon`, `carbon`, `hydrogen` and `helium`.

Within the matched group the scheduler picks the best eligible account, sticky **per group**. The Claude pick and the Codex pick advance independently. An unrecognized or absent model falls back to `default_group`.

Turn routing **off** (`routing.enabled = false`) for the older behavior: the `model` is ignored for selection and Codex accounts become a cross-group overflow pool. A request lands on the best Claude/API account and only spills to Codex when every Claude account is exhausted.

```json
"routing": {
  "enabled": true,
  "claude_models": [],
  "codex_models": [],
  "grok_models": [],
  "openrouter_models": [],
  "gemini_models": [],
  "default_group": "claude",
  "on_empty_group": "error"
}
```

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | On = model→group routing; off = Codex-as-overflow behavior. |
| `claude_models` | `[]` | Models routed to the Claude group. Empty keeps the builtin rules; a non-empty list replaces them. |
| `codex_models` | `[]` | Models routed to the Codex group with the same semantics. |
| `grok_models` | `[]` | Models routed to the Grok group with the same semantics. |
| `openrouter_models` | `[]` | Models routed to the OpenRouter group with the same semantics. Empty keeps the builtin `or-` prefix, exact `or`, and `openrouter/` prefix rules. |
| `gemini_models` | `[]` | Models routed to the Gemini group with the same semantics. Empty keeps the builtin `gemini` prefix and exact `argon`, `neon`, `carbon`, `hydrogen` and `helium` rules. |
| `default_group` | `"claude"` | Group for an unmatched or model-less request: `"claude"`, `"codex"`, `"grok"`, `"openrouter"`, or `"gemini"`. |
| `on_empty_group` | `"error"` | When the matched group has no configured account: `"error"` returns a 404 `not_found_error`; `"fallback"` tries the remaining groups in the fixed `claude → codex → grok → openrouter → gemini` order and the first group with an account serves the request. |

Override tokens in the per-group model lists are matched in order, first-match-wins, case-insensitively. A bare token is a **prefix** (`"gpt-"`); prefix it with `~` for a **substring** (`"~codex"`) or `=` for an **exact** match (`"=gpt-6.2-sol"`).

### Selecting the Codex model from Claude Code

The inbound `model` string **is** the selector — point Claude Code's model at a Codex-group model and the proxy routes the request to a Codex account:

```bash
# Per-session: route this Claude Code session's requests to the Codex group
ANTHROPIC_MODEL=gpt-6.2-sol claude
```

or set the model in Claude Code's own model setting:

```text
/model gpt-6.2-sol
/model gpt-6.2-sol[1m]
```

For account *selection*, the model string's only job is to choose the group. Any `gpt-*` / `codex` / `o1`–`o4` string that classifies to the Codex group is routed there. The model actually sent upstream is the one you asked for whenever llmux recognizes it: the known codex ids (`gpt-6.3-astra`, `gpt-6.2-sol` / `-astra`, `gpt-6.1-sol` / `-terra`, `gpt-6-astra` / `-sol` / `-luna`, `gpt-5.6-sol` / `-terra` / `-luna`, …) pass through verbatim, the bare aliases resolve to the newest generation of that variant (`astra` → `gpt-6.3-astra` (since 2026-12-13), `sol` → `gpt-6.2-sol` (since 2026-11-18), `terra` → `gpt-6.1-terra` (since 2026-11-10), `luna` → `gpt-6-luna`; bare `gpt-5.6` / `gpt-6` / `gpt-6.1` / `gpt-6.2` / `gpt-6.3` → that generation's flagship — see [models.md](models.md#alias-semantics)), and a trailing `[1m]` is stripped before the request leaves llmux, so `gpt-5.6-terra[1m]` reaches the backend as `gpt-5.6-terra`. Only an unrecognized id or a model-less request falls back to `codex.default_model` (default `gpt-5.6-sol`), set in config or live from the dashboard. `/llmux/status` reports the per-group current accounts under `current_by_group` and keeps a representative scalar `current` for back-compat.

### Context-window display for Codex models

Claude Code computes the window locally from the submitted id. Older versions assumed 200,000 tokens for an unknown id; since 2.1.323 the default assumption is 1,000,000. `llmux run` names the real window of each codex, grok and openrouter model at the start, which sets `/context` and the point where Claude Code compacts ([measurements and limits](models.md#where-claude-code-compacts)). Neither the Messages response nor the web dashboard does.

`llmux run --codex` instead injects a [temporary Codex catalog](models.md#codex-model-picker). For the current GPT-5.6 and GPT-6 rows, base defaults are 272,000 or 500,000 and the native maximum is 872,000. The `[1m]` rows select up to that maximum, not a million tokens.

To select the extended catalog row in Claude Code:

```text
/model gpt-6.2-sol[1m]
```

`gpt-6.2-sol[1m]` still routes to the Codex group: the `gpt-` prefix still matches, and the suffix is stripped for routing/usage attribution — and, since 2026-08-21, on the codex request path too, so the suffix works on any codex id or alias (`gpt-5.6-sol[1m]`, `sol[1m]`) without degrading to the pin.

How much a 1M display over-reports depends on the model. For the gpt-5.6 family it is modest: probes 2026-08-21 against the ChatGPT-account backend accepted **910,229** input tokens on `gpt-5.6-sol` and were rejected at ~936k, and OpenAI publishes 1,050,000 total for the family — which is why `gpt-5.6-sol[1m]` / `gpt-5.6-terra[1m]` are catalog rows (see [models.md](models.md#the-codex-1m-rows)). `gpt-5.5`, a 272k model for which the 1M display was a pure client-side workaround, left the catalog on 2026-11-19 ([#309](https://github.com/2lab-ai/llmux/issues/309)): the ChatGPT-account backend rejects it.

If a long session still blocks near the mid-200k range, use the empirical compaction workaround in [FAQ: gpt-5.5 context stops around 265k](faq.md#gpt-55-stops-around-265k-context-what-should-i-do).

## Codex backend

A ChatGPT/Codex subscription credential can be added with `llmux login --codex` (browser OAuth, falling back to importing `~/.codex/auth.json`) or imported directly:

```bash
llmux import --from ~/.codex/auth.json
```

The Codex provider translates Claude Code Messages requests into the Codex Responses backend and converts the stream back into Anthropic Messages SSE (or an aggregated Messages JSON response for `stream: false`). The upstream model, a fast (`priority`) service tier, and reasoning effort are configurable (`codex.default_model` / `codex.fast` / `codex.reasoning_effort`) and adjustable live from the dashboard (`m` / `f` / `e`). Text, reasoning summaries, ordinary client-defined tools, and the bounded image subset below are supported. `/v1/messages/count_tokens` is answered locally; unsupported legacy translated endpoints return 501. The separate `/v1/responses` (alias `/responses`) and `/v1/models` routes are supported; see [Codex frontend](codex-frontend/README.md).

### Codex / Grok compatibility contract

These are **subscription gateways**, not the public OpenAI or xAI API: Codex uses `https://chatgpt.com/backend-api/codex/responses`; Grok uses `https://cli-chat-proxy.grok.com/v1/responses`. Shared Responses syntax does not imply identical capabilities or budgets. Anthropic and OpenRouter passthrough behavior is unchanged by this contract; unsupported translated input is not a reason to silently fall back to another provider.

| Messages input / behavior | Codex | Grok |
| --- | --- | --- |
| User PNG/JPEG/**WebP** base64 images | Supported as `input_image.image_url` data URIs, bytes forwarded verbatim | Same |
| User **GIF** base64 images | Forwarded verbatim — the gateway accepts GIF (live probe 2026-09-17) | Decoded and re-encoded as PNG; this gateway answers a GIF with `400 invalid_image` |
| Animated GIF | Forwarded verbatim, all frames intact (nothing is parsed) | Local HTTP 400; a PNG cannot carry the frames and llmux will not forward only the first |
| Images nested in user `tool_result.content` | Supported in `function_call_output.output` content arrays, preserving text/image order | Same (a GIF is converted in place) |
| URL images, other media, unknown content blocks | Local HTTP 400; never fetched or silently dropped | Same |
| `tool_choice` | `auto` → `"auto"`; `any` → `"required"`; `none` → `"none"`; `tool{name}` → `{"type":"function","name":name}` | Same |
| Absent/empty tools | Omit `tools`, `tool_choice`, and `parallel_tool_calls` together (`auto`/`none` are vacuous) | Same |
| Web search (`web_search_*` tool; Claude Code's WebSearch) | OpenAI's servers search. The answer has the pages and the count like one from Anthropic; `max_uses` is left out, and `blocked_domains` goes up with a warning ([details](responses-compatibility/spec.md#r2--tools)) | Same, on xAI's servers |
| Other tools that Anthropic's servers run (`web_fetch_*`, `code_execution_*`, `advisor_*`) | Left out; omission/warning `server_tools`; strict mode returns 400 | Same |
| Deferred tools (`defer_loading`; Claude Code's tool search) | Sent from the `tool_reference` that loads them on, as an `additional_tools` item in place, so earlier reasoning and the cached prompt stay valid ([details](responses-compatibility/spec.md#r2--tools)) | Sent from then on at the end of `tools` |
| Positive-integer `max_tokens` | Omitted upstream; omission/warning `max_tokens`; strict mode returns 400 | Forwarded unchanged as `max_output_tokens`; warning `max_tokens_semantics`; strict mode returns 400 |
| Prior assistant `thinking` / `redacted_thinking` | A block llmux signed `llmux-rs1:codex:` (Codex's own reasoning) is replayed as a `reasoning` item in place; any other is omitted with matching omission/warning names, and strict mode returns 400 | Same, for `llmux-rs1:grok:` |
| Top-level `thinking` configuration | Validate shape, then omit with `thinking_config` omission/warning; strict mode returns 400 | Same |
| Other generation controls | Non-null `temperature`/`top_p`/`top_k` or nonempty `stop_sequences`: local 400; scoped monitor/title exceptions below | Same, without the scoped exceptions |
| Text/tool-only `count_tokens` | Local `o200k_base` estimate of translated text and schemas; `X-Llmux-Token-Count: estimate` | Same |
| Image `count_tokens` (top-level or nested) | Local HTTP 400: no reliable image-token estimate | Same |
| `prompt_cache_key` / `session-id` | One key per shared prefix (hash of the translated tools, else the instructions), so requests that can reuse one cached prefix share a route | The same key in `prompt_cache_key`; no header |

Image validation requires `source.type: "base64"`, nonempty valid base64, a decoded size of at most **20 MiB per image**, and a `media_type` the target gateway accepts — measured, not assumed (live probes 2026-09-17): Codex answered 200 to `image/png`, `image/jpeg`, `image/webp` and `image/gif`; Grok answered 200 to the first three and refused GIF with `400 {"code":"invalid_image", … "Downloaded response does not contain a valid JPG, PNG, WebP, or ICO image."}`. Anything the gateway accepts is forwarded **byte-for-byte and never parsed**, so llmux cannot degrade an image it was not asked to change. The one conversion is **GIF on Grok**: the frame is decoded and re-encoded as PNG (transparency preserved), and the resulting PNG is subject to the same 20 MiB cap. That conversion is additionally bounded by a **128 MiB decode budget** (`width × height × 4`, checked from the GIF's logical screen descriptor before any pixel buffer is allocated, so a small file declaring huge dimensions is refused rather than decoded; this llmux-owned budget is the only size limit on the path — the `gif` backend imposes none when `image` hands it a caller-owned buffer — so an oversized image is always a typed 400 naming the dimensions, never a decoder-internal "not decodable"); an **animated** GIF (more than one frame in the container) or an undecodable one is refused outright on Grok, while Codex forwards it whole. A media type outside the gateway's set is a local 400 naming the field path, the flavor and that flavor's accepted list. Grok's own minimums (at least 8 px per side and 512 total pixels) are not enforced locally — such an image is forwarded and the gateway's 400 propagates. This is a bounded llmux contract, not support for every upstream image format. Images on assistant/system/developer roles, documents, audio/video, malformed structures, and nameless tools return a typed local 400 with a field path, not raw payload data. `tool_use` requires valid id/name/input; `tool_result` requires a nonempty `tool_use_id`, and `is_error: true` is preserved by an explicit error-text prefix. Named choices must refer to a declared tool; `any`/`tool` require nonempty tools. `disable_parallel_tool_use` must be boolean and maps to the inverse `parallel_tool_calls`; there is no fallback from an invalid choice to `auto`.

**Compatibility policy and headers.** Omit `X-Llmux-Compatibility` or send `X-Llmux-Compatibility: compat` for the default policy. It permits only the enumerated semantic losses above; it does not make unsupported content acceptable. Successful translated responses advertise sorted, deduplicated field-name lists when relevant:

- `X-Llmux-Omitted-Fields`: fields actually omitted (`max_tokens` on Codex, `thinking`, `redacted_thinking`, `thinking_config` for top-level thinking configuration, `web_search.max_uses`, `server_tools` for tools that only Anthropic runs, and `server_tool_use` / `web_search_tool_result` for the searches of earlier turns).
- `X-Llmux-Compatibility-Warnings`: omission names plus `max_tokens_semantics` on Grok and `web_search.blocked_domains` on Codex. Both are forwarded and **not** listed as omitted. On Gemini, `system_message_as_user` marks a mid-conversation `role:"system"` message carried as tagged user text (Gemini has no operator role); Codex/Grok carry it as an in-place `developer` item with no warning.
- A structured WARN records provider, field list, and request id. These headers/logs are machine-readable diagnostics, **not a promise that Claude Code displays a warning**.

Send `X-Llmux-Compatibility: strict` to reject any such issue with HTTP 400 **before upstream traffic or credential refresh**. Other header values and invalid/nonpositive/noninteger limits also return 400. Since normal Messages clients send `max_tokens`, strict mode will reject those Codex/Grok requests rather than pretend to enforce an equivalent budget.

**Claude Code auto-mode monitors.** With routing enabled, llmux remembers the
provider of the main CLI model for each tenant/device/session (at most 4096 entries,
six hours, cleared on daemon restart). In a Codex main session the auto-mode
security monitor uses `claude_code.auto_classifier_model` (default alias `luna`);
in a Grok main session it uses the Grok pin (the `grok` alias). Both run at
**medium** effort, independent of the main model's effort/fast settings and of the
global `grok.reasoning_effort`. Main model changes update this context; the
session's startup warmup (`max_tokens: 1`, no tools) seeds an unknown session;
subagents, quota/count probes, compact/summary and other control calls do not.
Unknown sessions, other endpoints, routing-disabled traffic and Claude main
sessions keep normal routing. The monitor does not fall back to Claude when the
main provider is unavailable.

The adapter recognizes the monitor system contract, supports Stage 1 severity and
Stage 2 thinking/severity/category, and retains historical block verdict support.
Only its single closing-tag `</severity>` or `</block>` stop is handled locally:
llmux validates the actual completed model output, removes that closing delimiter
and reports `stop_reason: stop_sequence`. No-stop Stage 2 retains the full output,
including optional category. Both JSON and SSE clients receive a validated answer;
SSE is buffered for these short control calls. No approval is manufactured on
timeout, malformed output, truncated completion, or provider failure. The total
deadline is 60 seconds; a successful upstream stream over 1 MiB is refused.

Original requested Sonnet model/stop remain in raw-io; the upstream half and
activity model show the effective configured model/medium. The route trace includes
`reason=non_claude_main_session_harness_request` with the target group and effort. `classifier_local_stop` appears in
compatibility warnings when the local adapter is used. **Strict mode still rejects
unsupported original controls**, and ordinary stop requests still return 400.
This local output boundary is not a generation or billing cap; Codex still omits
`max_tokens` and top-level thinking configuration with existing diagnostics.
See [provider contract and dated tests](provider-compatibility.md#claude-code-auto-mode-monitors).

**Other generation controls.** Outside the scoped monitor and [title](#claude-code-internal-model-routing) exceptions, non-null `temperature`, `top_p`, and `top_k`, and nonempty `stop_sequences`, are rejected locally with 400 because their subscription-gateway mapping is unverified; public API support does not establish that mapping. Empty `stop_sequences` is vacuous; malformed stop sequences return 400. Top-level `thinking` configuration is separate from prior assistant thinking blocks: its shape is validated, then the configuration is omitted with `thinking_config` in both diagnostic lists (strict mode: 400). Do not assume `budget_tokens` or disabled reasoning is enforced. Counting sends no generation controls upstream and produces no inference-only omission warnings. This is a bounded list of known controls, not a claim that every present or future Anthropic field is faithfully handled.

**Limits are not billing caps.** Codex's subscription endpoint rejected `max_output_tokens: 16` in the dated probe below; llmux does not send it, clamp it, or fake truncation. Grok accepted that field and stopped at an observed 16 non-reasoning output tokens, but reported **302 output tokens including 286 reasoning tokens**. That is evidence of a visible-output cap for that fixture, not an Anthropic-equivalent total-generation budget or a billing guarantee. Reasoning usage can be additional to the requested visible output. A `response.incomplete` (or a `response.completed` envelope with `status: "incomplete"`) whose reason is `max_output_tokens` maps to Messages `stop_reason: "max_tokens"`, retaining partial text and usage. Other incomplete reasons become an Anthropic error event for SSE or HTTP 502 for aggregate JSON. Truncated tool arguments must never be repaired to an executable `{}` call; clients must not execute incomplete tool calls.

**Reasoning continuity (since 2026-11-10).** When the client asks for thinking, each response's encrypted reasoning comes back as a `thinking` block whose `signature` is `llmux-rs1:<codex|grok>:<ciphertext>`; the client sends it back and llmux replays it to the same provider as a `reasoning` item, so the model keeps its reasoning across tool calls. Builds before 2026-12-28 sent Codex [an empty copy](responses-compatibility/spec.md#the-announced-copy-is-empty-2026-12-28) instead, and the model started over at every step. When Codex does not read reasoning it was sent, the log says `codex did not read reasoning this request sent back` with the reason, for example `organization_mismatch` after a move to another account. Anthropic signatures and the other provider's ciphertext are still omitted, and a switch back to Claude strips `llmux-rs1:` blocks. Replayed reasoning counts as input tokens. Returned reasoning summaries are not a continuity mechanism. Thinking blocks in other roles are rejected. Grok's process-wide cache key is removed because the public reference describes routing through `x-grok-conv-id`, not because a cross-session data leak was established. Upstream text is relayed verbatim, including literal XML or artifact-looking text; there is no heuristic output scrub. Reported output usage retains the upstream total including reasoning, without subtracting reasoning or clamping it to the requested limit.

**Counting is an estimate, not upstream usage.** Codex and Grok count the translated
instructions, roles, text, calls, arguments, results, tool definitions and structured output
format with a bundled `o200k_base` vocabulary. Codex estimates message and call
framing instead of counting the text of random call IDs. Grok counts fields only.
A valid count is at least one. It uses no network request or credential refresh.
Nested schemas, private framing and the token cost of
replayed opaque reasoning can make measured usage differ. Only the response measurements
feed the active window and pricing. Malformed input, images and audio return 400. If a
local counting worker fails the proxy returns 502, not a fabricated `1`. Gemini and
OpenRouter retain their earlier heuristic. Diagnostic trace sections still describe the
source request in characters divided by four; they are not the client preflight total.

### Compatibility evidence and scope

The following official sources were inspected on **2026-09-11**. OpenAI source links are pinned to Codex `rust-v0.154.0`, commit `6b9826e3aa83b1a5947db50f4332cb9c65f1b340`; xAI URLs are live documents, so the fetched OpenAPI snapshot is identified by SHA-256 `492ae8625849e4f8bffdc576cead51856a41c874a3ccaab59a3aa0b704e1653f`.

- [Codex request struct](https://github.com/openai/codex/blob/6b9826e3aa83b1a5947db50f4332cb9c65f1b340/codex-rs/codex-api/src/common.rs#L281-L307) has no `max_output_tokens`. Its string-typed tool choice alone is not proof of named-choice support.
- [Codex image content](https://github.com/openai/codex/blob/6b9826e3aa83b1a5947db50f4332cb9c65f1b340/codex-rs/protocol/src/models.rs#L856-L874) and [tool-result image content](https://github.com/openai/codex/blob/6b9826e3aa83b1a5947db50f4332cb9c65f1b340/codex-rs/protocol/src/models.rs#L2055-L2070) define the wire shapes.
- [xAI Responses reference](https://docs.x.ai/developers/rest-api-reference/inference/responses.md), [OpenAPI schema](https://docs.x.ai/openapi.json) (`ModelToolChoice`, `FunctionToolCallOutput`, `ModelRequest`), and [image guide](https://docs.x.ai/developers/model-capabilities/images/understanding.md) document flat named choices, multimodal tool outputs, PNG/JPEG, and the 20 MiB limit. These describe **api.x.ai**, not a guaranteed subscription-gateway contract. In particular, the public reference says the output limit includes reasoning; the gateway fixture below does not demonstrate that equivalence.

Synthetic gateway probes on **2026-09-11**, models **`gpt-5.6-sol`** and **`grok-4.6`**, observed: user PNG + flat named choice returned `report_color(red)`; `required` returned a function call; nested tool-result PNG returned blue; `none` returned `OK` without calls. Codex rejected the cap field with 400; Grok produced the incomplete/usage result above. These are single observed fixtures per case, not universal model/version guarantees, JPEG-specific live proof, or proof that named choice excludes additional prose. Raw account identifiers, transcripts, and credentials are deliberately not reproduced.

## OpenRouter backend

Add an OpenRouter account with the browser OAuth PKCE flow:

```bash
llmux login --openrouter
```

llmux opens `https://openrouter.ai/auth`, takes the callback on a localhost port, and exchanges the code for a long-lived `sk-or-v1-…` API key. There is **no token refresh**: the exchange yields an API key rather than an expiring access token, so the credential is never rotated. The account is named `or:<key label>` (the label comes from `GET /api/v1/key`), or `or:key-N` when no label is available.

If a browser cannot be opened, the callback times out (2 minutes), or the local port cannot be bound, the flow degrades to a key prompt on its own. You can also ask for that prompt up front — it is the way to reuse a key you already have:

```bash
llmux login --openrouter --paste
```

`--paste` requires `--openrouter`. The key is read from stdin, never printed back, and is masked in logs like every other credential.

Unlike the Codex and Grok backends, the OpenRouter provider is a **passthrough, not a translator**: OpenRouter exposes a native Anthropic Messages endpoint (`POST {openrouter.upstream}/messages`), so the Messages format is not converted and there is no SSE conversion on this path. The body is still normalized twice, not forwarded byte-for-byte: the `model` field is rewritten to the wire slug, and `thinking` blocks with a missing or empty `signature` — the ones the Codex/Grok translators synthesize — are stripped, dropping any message the strip leaves with an empty content array, because OpenRouter's Messages schema requires that signature. The Claude-Code-local `anthropic-beta` / `anthropic-dangerous-direct-browser-access` headers are also dropped. `/v1/messages/count_tokens` is answered locally (OpenRouter has no equivalent endpoint). The per-backend difference matrix is [provider compatibility](provider-compatibility.md).

Model selection is the `or-` prefix — `/model or-nemotron-3-ultra` routes to the openrouter group and reaches OpenRouter as `nvidia/nemotron-3-ultra-550b-a55b:free`. A bare `or` (or a model-less request) uses `openrouter.default_model` (default `nvidia/nemotron-3-ultra-550b-a55b:free` since 2026-11-18), `or-<vendor>/<slug>` passes through verbatim for the models llmux does not curate, and an unrecognized bare name is forwarded as typed so OpenRouter's own 404 reaches you. The curated rows, their wire slugs, and their context windows are in [models.md](models.md#alias-semantics).

Cost: the four curated models are free (`$0` in and out). An uncurated openrouter model has **no known rate** — the Usage screen shows no cost for it rather than `$0`, because the same group also fronts OpenRouter's paid catalog.

## Gemini backend

Add a Google Antigravity (Gemini) account with the Google OAuth browser flow:

```bash
llmux login --gemini
```

llmux does not ship Antigravity's Google OAuth client. Configure it first with `gemini.client_id` and `gemini.client_secret` in `llmux.json`, or with `LLMUX_GEMINI_CLIENT_ID` and `LLMUX_GEMINI_CLIENT_SECRET` (a non-empty environment value wins); see [Gemini backend](configuration.md#gemini-backend). Without it the command stops with `gemini OAuth client not configured: …` before the browser opens, and so do the dashboard's and the daemon's Google logins. A token refresh without it answers the request with the same message and never marks the account for re-login. The daemon reads these settings at startup, so restart llmux after setting them.

Before it starts, the command prints a terms-of-service warning: Google states that using Antigravity through third-party tools or proxies violates the Antigravity ToS, and it has suspended accounts for it (sources in [Gemini accounts](configuration.md#gemini-accounts)). The OAuth callback lands on `localhost:51121`. If the browser flow fails (with the client configured), the command falls back to importing an existing Antigravity CLI login, which `llmux import` also picks up (`~/.gemini/antigravity-cli/antigravity-oauth-token`). The dashboard's `n` picker has the same Google login as its **Gemini (Google OAuth)** row (same warning first; the flow runs in the client, with the OAuth client from that machine's own `llmux.json` or environment, and the account is injected into the local or attached daemon), and Islands offers it as **Sign in to Google (Gemini)**; the daemon's login API accepts `gemini`, `google` or `antigravity` as the provider name. The account is named `gemini:<email>`, and its GCP project is resolved through Cloud Code (`loadCodeAssist`) and stored with it. An imported login does that lookup at import time when its stored token is valid for more than 60 s, without refreshing the token; otherwise, or if the lookup fails (`warning: Cloud Code project not resolved yet (…)`), the daemon resolves it on the first model request, a manual usage refresh or a scheduled usage poll, whichever comes first (the usage paths only while the stored token is valid for more than 5 minutes, never in the startup usage pass).

The Gemini provider is a **translator**, like Codex and Grok: incoming Messages requests become Cloud Code `v1internal:streamGenerateContent?alt=sse` requests, and the stream comes back as Anthropic SSE (or aggregated Messages JSON for `stream: false`). Codex Responses requests are converted to Messages first. Tool calls carry Gemini thought signatures. llmux hands the client its own tool id for every call (`toolu_gemini_…`), caches the signature and Google's call id per (session, tool id), and on the next turn sends both back upstream under Google's id. On `/v1/messages`, what the translator leaves out (`max_tokens`, `thinking_config`, `thinking`, `redacted_thinking`, `server_tools`, `disable_parallel_tool_use`) is named in `X-Llmux-Omitted-Fields` / `X-Llmux-Compatibility-Warnings`, and `X-Llmux-Compatibility: strict` turns any omission into a local 400 before refresh or upstream traffic. URL images, unsupported media types and unknown content blocks are a local 400 naming the JSON path, and `/v1/messages/count_tokens` is answered locally. Codex CLI (`/v1/responses`) requests served by Gemini carry no compatibility headers yet, and strict mode does not refuse them. The per-backend difference matrix is [provider compatibility](provider-compatibility.md#gemini-no-cap-sent-thought-signatures-replayed).

Model selection is from Codex or agy ([Running the Antigravity CLI](#running-the-antigravity-cli-through-llmux)): `-m gemini` selects `gemini-helium-high`, `-m argon` selects `gemini-4-argon-high` (likewise `-m neon` / `-m carbon` / `-m hydrogen` / `-m helium`, each its model's High row), and a level id such as `gemini-4-neon-xhigh` or `gemini-3.8-flash-low` picks the thinking level (`llmux run --codex -- exec -m gemini '…'`). Claude Code cannot select gemini models (2026-10-15): Google's Antigravity backend refused Claude Code requests (429 `RESOURCE_EXHAUSTED` while the same account served Codex with 200 in the same minute), so `llmux run` leaves gemini rows out of the Claude Code picker, and a Claude Code request that routes to the gemini group — on any path, `count_tokens` and `/v1/responses` included — gets a local `400 invalid_request_error` (in the OpenAI error shape on `/v1/responses`) whose message is the requested model, `: `, and then `gemini models are not available from Claude Code: Google's Antigravity backend refuses Claude Code requests, so llmux does not forward them. Use gemini from Codex: llmux run --codex -- -m gemini`. No request reaches Google; other Anthropic-Messages clients are not affected, and gemini usage stays visible in the TUI and `llmux status`. The account's plan decides the model (read 2026-12-27): Helium, which `gemini` names since that day, and Hydrogen are on every plan, Neon and Carbon need paid Pro, Ultra or Enterprise, and Argon and Gemini 3.8 Flash need Enterprise; a model the plan lacks returns 404. Rows, aliases and plans: [models.md](models.md#gemini).

Quota and errors: the usage poller reads one 7-day window from Cloud Code `fetchAvailableModels` (`quotaInfo`). There is no 5-hour window, the idle probe skips gemini accounts, and resets are refused (422). The TUI header shows `gemini N acc`. A 429 `RESOURCE_EXHAUSTED` parks the account for the `RetryInfo` delay (`QUOTA_EXHAUSTED` without a delay: until the known reset, else for an estimated hour). A 403 that names the Terms of Service or a suspension benches the account with an explicit message.

Cost: the Usage screen prices gemini requests with the public Gemini API list prices, for display only ([models.md](models.md#model-sweep-2026-10-15)); subscription traffic is not billed per token.

## Development

```bash
just check    # cargo fmt --check + cargo clippy --all-targets -- -D warnings + cargo test
# after npm ci --ignore-scripts in bridge/:
just check-bridge  # actual pinned SDK + bridge regression tests
just build    # cargo build --release --locked
```

Contributor conventions are in [`../AGENTS.md`](../AGENTS.md).

## Claude Code internal model routing

Claude Code sends requests of its own beside the user's turns — session title,
quota probe, notification status check, security monitor, recap, suggestion,
helper and subagent turns — and names a Claude model for each one. When the
session's main model is served by Codex or Grok, every recognised harness request
that names a Claude tier (`opus`, `sonnet`, `haiku`) is served by the main
provider's model for that tier ([design](../.prd/27-claude-code-harness-requests.md)):

| Harness request | Codex main | Grok main |
| --- | --- | --- |
| title, quota, status (Haiku) | `luna`, low | `grok`, low |
| security monitor (Sonnet) | `auto_classifier_model` (`luna`), medium | `grok`, medium |
| helper / subagent / recap / suggest naming Haiku, Sonnet, Opus | `luna` / `terra` / `terra`, client effort | `grok`, client effort capped at low / medium / high |

Codex uses the smaller models through `claude_code.gpt_model_mapping` and
`claude_code.auto_classifier_model` ([configuration](configuration.md#claude-code-internal-models-claude_code)).
Grok has one model line, so it keeps the `grok` alias (the configured pin) and lowers
effort; the request-owned effort wins over the global `grok.reasoning_effort`. Every
target is an alias resolved on each request, so a model update moves these requests
with no config change. Requests that name the main model itself (warmup, compact)
or a non-tier model (`fable`, an explicit GPT/Grok id) are not rewritten.
Titles are labeled `title`, the status check `status`; activity records the actual
effective model. Explicit main Claude choices remain authoritative, including a
switch after launch.

Startup quota and session-title calls can occur before the first main request
(Claude Code 2.1.322 starts the title about 255 ms before the first main turn).
Claude Code sends a warmup (`"Hi"`, `max_tokens: 1`, no tools) with the session's
current main model when a process starts a session; llmux uses it to learn an unknown
session's provider. It never overrides an observed main turn. After `/clear` there is
no warmup, so a title from a CLI session llmux has not seen yet waits up to 3 seconds for
that session's first main turn (measured 70 to 350 ms behind the title) and then
follows it; titles run in the background, so the wait is not visible. Agent SDK hosts
(their title carries the SDK identity and they never send a CLI main turn) do not wait. `llmux run` also supplies
`x-llmux-claude-launch-model` only when it can resolve the launch choice: explicit
`--model`, `ANTHROPIC_MODEL`, or ordinary user/project/local/flag settings model,
with native alias environment overrides considered. Both `--model=value` and
`--model value` work; `CLAUDE_CONFIG_DIR` is respected. Unrelated
`ANTHROPIC_CUSTOM_HEADERS` are preserved, and the reserved hint is stripped before
upstream forwarding. Hints only affect an exact quota probe or captured no-tools session-title request,
not arbitrary helpers, and never override an
observed session choice or populate session state.

This is a conservative resolver, not a clone of Claude Code settings: agent/routine
selection, resumed sessions, nonstandard settings-source/safe/restricted modes and
known managed policy/available-model restrictions suppress implicit inference.
Model-changing `settings.env` or global `.claude.json`/legacy `.config.json` environment overrides also suppress inference, because native
trust/merge rules can apply them after the launcher reads its own environment.
Normal `CLAUDE_CODE_OAUTH_TOKEN` authentication preserves launch-model inference;
a nonempty `CLAUDE_CODE_CUSTOM_OAUTH_URL` suppresses it because native Claude Code
selects a different global settings profile (2.1.292 profile selector, 2026-10-07).
Explicit `--model` still works with safe mode and settings-source flags unless a
known policy restriction makes it uncertain. Remote-only policy, worktree-specific
settings or native selection overrides not visible at launch cannot be inferred;
the first genuine main request supplies authoritative context. Direct `claude`
launches without `llmux run` also rely on that observed context.

For Codex sessions the quota call checks Codex availability. Actual Codex quota
headers remain available, but native Claude UI does not interpret them as Claude
usage percentages. llmux does not manufacture Claude limits/reset times. The
Codex gateway's existing output-cap omission also applies to this probe. See the
[provider contract](provider-compatibility.md#claude-code-internal-tasks).

Startup context requires `x-llmux-claude-launch-time` (Unix milliseconds) within
120 seconds and not in the future; both reserved headers are stripped upstream.
Expired, missing or invalid timestamps leave unknown sessions unchanged. Remote
clock skew can suppress bootstrap. Session state remains ephemeral: a daemon
restart inside that short window can reuse launch context until a main turn is observed.

### Login expiry

In short: a Claude login lasts about 29 days, a token refresh cannot extend it, and llmux now says how long each login has left and warns 5 days before it ends — sign in again (`llmux login`, or `n` in the dashboard) before then.

The token endpoint reports, on every login and refresh, how long the sign-in itself has left (`refresh_token_expires_in`). llmux stores the resulting end time on the account (`login_expires_at_ms`, see [configuration](configuration.md#account-types)). A refresh rotates the tokens but never moves that end: measured on 2026-11-16, a refresh that asked for a one-year access token received the usual 8 hours, and the sign-in's remaining 2.09 days were unchanged; four logins on a shared host died 28.7–29.9 days after the login that minted them. Claude Code itself does the same — it keeps the earliest reported end and warns 3 days ahead. llmux warns 5 days ahead, since a pool of many accounts needs time to re-sign each one.

Where it shows:

- **`llmux status`**: every Claude token line ends with `· login 12d` (or `· login ended`); a healthy account whose login ends within 5 days is listed under `needs action:` as `login expiring ×N`, with its time left and the login command.
- **Dashboard header**: `[WARN] LOGIN EXPIRING ×N in 1d12h <soonest account>` (below any failure condition).
- **Accounts table**: a ready account inside the window reads `ready · login 2d` in yellow; the active one `active · login 2d`. The row shows one unit, rounded down (`4d`, `7h`, `12m`, then `now`), so it fits the status column; the modal and `llmux status` give the exact time.
- **Account modal**: a `login` row in the token section, `ends 2d4h (11-18 14:50)`, or `end unknown until the next token refresh`.
- **Web console (구독)** — administrators can open the account details to check login expiry and authentication history. Use 다시 로그인 to renew access.
- **Documents**: `/llmux/status` and `/llmux/dashboard` add a nullable `login_expires_at_ms` per account.

The end is unknown for an account until its first refresh on this version (refreshes run every few hours). Like Claude Code, llmux keeps the earliest end it has been told for a login (a slow response computes a slightly later one); a new login replaces it. A benched account shows its auth failure instead (see below).

### Account authentication failure status

In short: a benched account's row names **why** it is benched and every
surface says **what to do** — `! 400 login expired` means the login reached its
lifetime and you sign in again (`llmux login`, or `n` in the dashboard).

The row shows the HTTP status actually observed and the classified cause, for
example `! 400 login expired`, `! 400 login rotated`, `! 401 token rejected`.
A paused account shows `paused`; when authentication also fails, the same line
shows `paused + 400 login expired`. A failure whose cause the daemon did not
classify (an older daemon) keeps the generic `! 404 auth X`, and one without an
HTTP response shows `! auth X` / `paused + auth X`, without an invented status
or cause. Pause and authentication health remain independent; the label changes
only the display, not scheduling priority or retry policy.

| Label | What happened | Fix |
|---|---|---|
| `login expired` | the token endpoint answered `invalid_grant` / "refresh token expired": the login reached its lifetime (Claude sign-ins measured on a shared host died 28.7–29.9 days after the login that minted them) | sign in again on the daemon's host |
| `login rotated` | `invalid_grant` / "not found or invalid": another holder of the same login (a second daemon, a copied config) refreshed first | sign in again; keep each login on one daemon |
| `login revoked` | `invalid_grant` / "… revoked": revoked in the provider's settings, or rotated elsewhere | sign in again |
| `refresh rejected` | any other refresh rejection (a bare `invalid_grant`, a 401 from the token endpoint) | sign in again |
| `client rejected` | `invalid_client`: the provider refused llmux's OAuth client, not the account | `llmux update`, then sign in again if it persists |
| `token rejected` | the provider refused the access token, even after a refresh where one was possible | sign in again |
| `key rejected` | the provider refused an API key (nothing to refresh) | add a valid key (`llmux login --api`) |
| `account rejected` | the provider refused the account itself on a request | check the account's standing, then sign in again |
| `access suspended` | the provider suspended the account (Google ToS on gemini) | resolve it with the provider, then sign in again to re-enable it; or `llmux remove` |
| `usage forbidden` | the Claude usage endpoint answered 403 | sign in again |

Where it shows:

- **`llmux status`** prints a `needs action:` block after the account list:
  benched accounts grouped by cause, each group with the why, every member with
  how long ago it was benched, and the fix (`llmux login --codex` etc. for the
  account's kind). An auth-failed account with no recorded cause still appears,
  as `auth failed`.
- **Dashboard header** (local and attached): the verdict leads with the auth
  condition and names the cause, e.g. `[FAIL] AUTH BROKEN: login expired ×4 ·
  re-login <first account> +1` (`+N other` when the benched accounts carry
  different causes). A benched account's failing usage poll is not reported as
  a separate `POLLER STALE`: the dead login is the cause, the stale poll its
  symptom. With no recorded cause the verdict stays `AUTH BROKEN` / `AUTH
  BROKEN +N`.
- **Account modal** (click a row): `cause` (label and why), `since` and `fix`,
  including "press `n` (new login) here and sign in as this account".
- **Detail pane extras** (a band dragged taller): the cause, when, the status
  and the fix, in place of the last history receipt.
- **Documents:** `/llmux/status` and `/llmux/dashboard` keep
  `status: "auth_failed"`, the nullable `auth_failure_status` and the `blocked`
  label, and add a nullable `auth_failure` object — `/llmux/status` carries
  `{cause, label, why, fix, needs_relogin, since_ms}` (`cause` is a stable id
  such as `login_expired`); the dashboard document carries `{cause, at_ms}` and
  the attached dashboard renders the rest itself. A cause the attached
  dashboard does not know (a newer daemon) reads as unclassified.

A benched account's usage is not polled: its login is dead, so every poll would
fail (401, then 429 once the endpoint rate-limits the dead token) and take a
slot of the shared one-poll-per-10-seconds budget the live accounts need. The
re-login that heals it is scheduled for a fresh poll at once.

A permanent refresh rejection uses the refresh endpoint's status. A second
upstream 401 after a successful forced refresh records 401. In the current
preview, a transient forced-refresh failure returns retryable 502 without
permanently excluding the account; its observed status/reason appears in the
history above. Ordinary inference 404 responses still relay and ordinary 503
responses remain transient.
A successful credential refresh or changed credentials on re-login clear the
stored failure code and cause; late failures from replaced credentials cannot
restore them. The strongest verdict on a credential stays its reported cause
(with its status and time): an account verdict (`account rejected`, `access
suspended`) outranks a named login verdict (`login expired` / `rotated` /
`revoked`, `client rejected`), which outranks a bare `refresh rejected`, which
outranks a symptom (a usage read already in flight answering 403, a request
401). A later failure of the same credential replaces the cause only when it
is at least as strong. An OAuth
description that names both expiry and revocation ("Token has been expired or
revoked.") is reported as `refresh rejected`, not as an expiry.
The numeric status and safe structured lifecycle receipts are included in account
documents; provider bodies and credentials are omitted.
