# Schedulers

Both client frontends use the same account pool, leases and quota accounting.
The Claude Agent SDK additionally supplies typed account-restriction errors to
this lifecycle; see [SDK error mapping](provider-compatibility.md#claude-agent-sdk-account-errors).

## What you experience

- **Selection stays within a provider group.** A Claude model is served by one of your Claude accounts, a `gpt-*` model by one of your Codex accounts. llmux never substitutes a different provider when one is exhausted; crossing providers is your explicit choice (`/model`, or a per-agent `model:` — see [multi-model-agents.md](multi-model-agents.md)).
- **Quota is finite and perishable.** Each account has a 7-day window that resets on a fixed timestamp; quota left unspent at a reset is gone.
- **`default` spends perishable quota first.** It prefers an eligible account whose soon-to-reset quota would otherwise expire unused, but stays on the current account unless another scores clearly higher (>25%), so prompt caches survive. This is a scoring preference, not a promise to always use the soonest-expiring account.
- **`round-robin` never switches proactively.** Fewest switches and best cache locality, at the cost of letting other accounts' quota expire.
- **A Claude 5.6 or Codex conversation stays with its reasoning.** Opus 5.6, Sonnet 5.6 and the Codex models can read their earlier reasoning only on the account that produced it, so llmux sends the conversation back there while that account can serve, unless you switch accounts or the key's own pool comes first. See [Conversations kept on their account](#conversations-kept-on-their-account).
- **You can pin or pause an account manually** (`p` in the TUI switcher; context menu in llmux-islands). Paused accounts are never selected.
- **You can save next week's quota.** Save mode holds every account whose weekly quota would still be there after a time you choose, so only quota that would be lost by then is spent. See [Save mode](#save-mode).
- **You can lend a subscription to one key.** Pools give a key its own subscriptions, used before the global ones. See [Pools](#pools).

## How selection works

Which account serves the next request is decided by the scheduler. Two algorithms ship; switch live with `S` in the TUI (persisted to `scheduler.mode`), or `POST /llmux/scheduler-mode {"mode": "default" | "round-robin"}`.

**Why switching matters:** the upstream prompt cache is scoped per account — every account switch invalidates it, and the next request re-reads the full conversation context uncached (token cost + latency). Both schedulers are therefore sticky on the current account; they differ in *when* they move and *who* is next.

## Eligibility (both modes)

An account can be picked only when ALL of these hold — the same pure gate drives selection, the TUI status column, and `/llmux/status`, so they can never disagree:

- auth healthy, not operator-**paused** (`p` in the TUI switcher, context menu in llmux-islands)
- not held by [save mode](#save-mode) (weekly reset after the save-mode cutoff)
- not cooling down (429 `retry-after` park)
- 7d utilization ≤ `scheduler.seven_day_max` (default **0.99**)
- usage data fresh (≤ `usage_max_age_secs`; if ALL accounts are stale, the gate degrades to headers-only mode instead of stalling)

Per-account overrides: `account_limits` in the config (TUI: `L` in the switcher, `"98,98"` = 7d,fbl percents) replace either ceiling for that account.

There is no 5-hour window (2026-11-10): no provider reports one any more, so llmux neither reads nor gates on it. A `five_hour` value in a usage response or a `five_hour_max` key in an older config is ignored. API-key and Grok accounts, whose per-minute token buckets used to fill that slot, are no longer throttled ahead of a 429: they react to the 429 and its `retry-after` only.

**Fable scope:** Fable-family requests are additionally refused an account whose Fable weekly bucket is constraining (≥ `scheduler.fable_weekly_max`, default **0.98**, reset-aware) or Fable-cooling. Non-Fable traffic ignores Fable state entirely — a Fable-exhausted account still serves everything else. Full Fable lane mechanics: [fable-scheduling.md](fable-scheduling.md).

## Conversations kept on their account

Two providers tie a model's private reasoning to the account that produced it. On another account they drop it with no error, and the model answers without its earlier reasoning. Back on the first account they read it again. Codex names the loss in its answer: the daemon log then says `codex did not read reasoning this request sent back`, reason `organization_mismatch`.

| Conversation on | What is tied | Which models can read it | Source |
|---|---|---|---|
| Claude Opus 5.6, Sonnet 5.6 | signed thinking blocks | Opus 5.6 its own and Sonnet 5.6's, Sonnet 5.6 only its own | [Anthropic: preserved thinking](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking#account-bound-thinking) |
| any Codex model | encrypted reasoning items | every Codex model on that account | [probes of 2026-11-10](responses-compatibility/spec.md#r4--prior-reasoning) |

llmux notes which account produced each block. A client sends the blocks back with every request (Claude Code and the Codex CLI both do), so each request shows where its reasoning is. Only blocks the requested model can read count. For Codex those are its reasoning items, or the `thinking` blocks that llmux made of them for a Messages client; a signature on any other block does not count. In both modes, inside the pool that serves the request:

- **It goes to the account that produced most of those blocks** (on a tie, the latest one) while that account can serve. A higher score elsewhere does not move it, and neither does a late usage reading.
- **It moves when that account cannot serve:** failed login, pause, save mode, ended loan, a 429 park, or the weekly ceiling. It then goes to another account that produced some of its blocks, or to the pool's current one. Once the first can serve again, the conversation returns if that account still holds the most blocks. The daemon log line `request served away from the account that holds its reasoning` names both accounts.
- **A request with nothing to keep is scheduled as usual:** a new conversation, or one just compacted, whose old blocks are gone. The same goes for a Messages client that did not ask Codex for thinking: it is given no reasoning to send back.
- **A manual switch wins** while it holds (5 minutes). To move conversations for good, pause the old account.
- **A key's [pool order](#pools) wins.** When a key's own subscription can serve again, its conversations go back to it, even if a shared one holds their reasoning.
- **Other traffic is unchanged,** and a kept conversation never moves the current account.

The cost: quota that is about to reset on another account can go unused while a conversation stays where it is.

llmux remembers the last 65,536 blocks, as hashes and in memory only. After a daemon restart it no longer knows who produced the older ones, so a running conversation may move once.

Not kept on an account:

- **Fable 5.2, Sonnet 5.5 and Haiku 5.5.** Anthropic lists the same limit for them. llmux does not note their blocks: conversations on those models are scheduled as before, and their blocks do not count for a 5.6 request either.
- **Claude through the Codex CLI or Antigravity,** which never send Claude's signed blocks back, and Codex models through Antigravity, which is given no Codex reasoning.
- **Grok.** Its reasoning is replayed too, but nobody has measured whether another account can read it.

## `default` — quota-maximizing

Ranks eligible accounts by `score = servable_now × urgency`: `servable_now` = the 7d headroom below the ceiling; `urgency` = 1–4× as the 7d reset approaches — soon-to-reset budget is perishable, so it burns first, while long-runway accounts are preserved as reservoirs. Sticky on the current account, but proactively switches when another account scores >25% higher (`SWITCH_MARGIN`) — it trades some cache locality for not letting quota expire unused.

## `round-robin` — sequential exhaust (fewest switches)

Stays on the current account until it is **hard ineligible** (ceiling hit, cooldown, auth, pause) — never a proactive switch — then moves to the **next account in roster order**, wrapping. Deterministic, score-free, and the minimum possible number of switches, at the cost of letting other accounts' soon-to-reset quota expire unused. Pick this when prompt-cache locality (long agent sessions) matters more than squeezing every window.

## Save mode

Save mode spends only the weekly quota that would be lost before a time you choose, and keeps the rest for after it. Example: on Friday you set the cutoff to Monday 15:00. Until then, an account whose 7-day window resets on Saturday serves; an account whose window resets on Tuesday is held, so its quota is still there when the week's work starts.

- **Turn it on or off:** `POST /llmux/save-mode {"until": <epoch seconds>}` turns it on, `{"until": null}` turns it off. The change applies at once and is saved to `scheduler.save_until`. The cutoff must be in the future and within 30 days. The soma-work dashboard has a top-bar switch for admins that calls this endpoint.
- **Which accounts it holds:** a subscription account (Claude, Codex, Grok, Gemini) whose 7-day window resets after the cutoff. A reset exactly at the cutoff serves. An account with no 7-day reading, or one whose window already reset, is treated as resetting a full week from now, because the next request opens a fresh window — so it is held unless the cutoff is more than a week away. Pay-as-you-go accounts (API keys, openrouter) have no weekly quota and are never held.
- **How strong the hold is:** the same as a pause. A held account is not selected, a manual switch to it is refused, and a manual pin on it ends. When every account that could serve is spent, requests get 429 until the cutoff — save mode does not fall back to held accounts.
- **When it ends:** at the cutoff, on its own. Held accounts serve again with no further step.
- **Accounts with no weekly reading:** a Grok account on a monthly plan reports no 7-day window, so it is held while save mode lasts. A Codex account learns its window only from traffic or an idle probe, so an account held only because its reset is unknown is still probed — the probe may show its week ends before the cutoff and release it. With `proxy.idle_probe.enabled = false` such an account stays held until the cutoff. An account held with a known reset — a 7-day reading after the cutoff, or a week that already reset (the next one ends a full week from now) — is never probed: a probe would spend the quota save mode keeps and could not release it.
- **When nothing can serve:** the 429 `retry-after` is never later than the cutoff, because the held accounts serve again then.
- **Where you see it:** a held account's status reads `saved · 7d resets in 3d4h`. `/llmux/status` carries `save_mode: {until, active, held}`. The dashboard's Settings screen has it as `Save quota`.

## Pools

Every subscription is in exactly one pool: `shared` (global use, where a new account lands), one client key's own pool `key:<key id>`, or a named pool ([configuration](configuration.md#subscription-pools)). Every request walks the pools of the key that sent it, in a fixed order:

1. the key's own pool `key:<key id>`;
2. its extra pools (`key_pools`), or the default order (`default_pools`) when it has none of its own;
3. `shared`, always last.

Keyless loopback and legacy-key requests start at step 2 with the default order. A subscription in `key:K` or in a named pool serves only the keys whose walk reaches that pool; moving it out of `shared` takes it out of global use.

- **Walking the order.** A pool with no account of the request's provider group is skipped. A pool whose accounts are all parked by a 429 with no `retry-after` is skipped on the first pass; on the second, such a pool serves a subscription this request has not yet had a 429 from while it has one. A pool with nothing eligible (ceiling, cooldown, pause, save mode) hands the request to the next pool — so a lent subscription at its weekly ceiling sends its key to `shared` with no 429. A ceiling seen in response headers moves the pool's current at once; one seen only by the usage poll moves it at the next evaluation tick (at most a minute), as for `shared`. Every request starts again at the first pool, so a subscription that recovers is used again at once. Only when every pool in the walk fails does the request get the usual outcome, computed over all of them: a short park then 502, or 429 whose `retry-after` is the soonest honest recovery of any pool in the walk (an upstream-mandated park or a weekly reset). A wait of 5 s or less stays on the same subscription.
- **Each pool schedules on its own.** Each (provider group, pool) keeps its own sticky current, Fable current and manual pin, so two keys on different pools never move each other's current. A named pool or a key's own pool may set its own `mode` (`default` / `round-robin`, `llmux pool mode`); without one it follows the scheduler's mode, and `shared` always does. Weekly ceilings, save mode and idle probes stay global.
- **When a loan ends.** From its end time the subscription is refused at once — by new requests, its pool's current and a manual pin or switch alike — and its status reads `loan ended`. Within a minute it is paused and back in global use (`shared`), and it stays paused until resumed. An end of `reset` given while the subscription has no weekly reading is resolved from the first reading whose reset is still ahead and stored; later readings and restarts never move a stored end.
- **Strict order, not least waste.** The walk always prefers the key's own pools, even while a `shared` subscription that resets sooner could expire unused.
- **Seeing it.** The TUI's `pool` column, `llmux status` and `/llmux/status` show each subscription's pool (`global`, the key's name, or the pool's name), and the next-pick order is shown per pool, each led by what that pool's scheduler would serve now, in its own mode ([operational reference](operational-reference.md#subscription-pools)).
- **Setting it.** A subscription's pool is set four ways, all through the same assign: the TUI (`d` in the account switcher, or **Pool…** in a row's right-click menu — `Global` or a key, `u` until the next reset); llmux Islands (right-click a tile → **Pool**, or the card's menu on Linux — [llmux Islands](llmux-islands.md#lend-a-subscription-to-a-key-pools)); the CLI (`llmux pool assign <account> key:<key name>`, `--until reset` ending the loan one hour before its weekly reset, `--until <time>` at that time, `llmux pool assign <account> global` to return it); and HTTP (`POST /llmux/pools/assign`). Named pools, key orders and the default order are set from the CLI or HTTP ([operational reference](operational-reference.md#subscription-pools)).

## Adding a scheduler

The selection logic is pure and lives in `src/scheduler/select.rs` (`pick_scoped`, `rank`, `round_robin_next`) — deterministic functions of `(PoolSnapshot, SelectParams, now)`, unit-tested without IO. To add a mode: extend `SchedulerMode` in `src/config/schema.rs`, branch in `pick_scoped`/`next_in_line`/`selection_order`, and document it here.

The full derivation, edge cases, and the wasted-quota simulation behind the `default` policy live in [`.prd/09-scheduler-perishability.md`](../.prd/09-scheduler-perishability.md).
