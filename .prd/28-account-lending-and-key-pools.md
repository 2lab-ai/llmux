# 28 — Explicit pools: subscriptions in pools, keys choose pool order

Status: **planned** — design fixed by the owner on 2026-12-11, and the readings in
[How this plan reads the owner's words](#how-this-plan-reads-the-owners-words) confirmed the same day.
Next: external spec review, then code.
Original requests and frozen scope: [account-lending/ssot.md](account-lending/ssot.md).
Scenario traces (written before code): [account-lending/trace.md](account-lending/trace.md).
Work units: [account-lending/loop.md](account-lending/loop.md).
Prior art and the as-built selection state: [research/key-account-binding-2026-12-10.md](research/key-account-binding-2026-12-10.md).

## Problem

llmux has one pool per backend group, and every key draws from it. A key cannot be given its own
subscriptions. A subscription lent for a few days cannot be kept for the keys it was lent to. Nobody
can see which subscriptions a key may use.

The trigger: a team lends unassigned subscriptions to a soma-work bot shortly before their weekly
refill. The bot should spend the lent ones first, fall back to its usual ones, and give the lent ones
back before the refill. (Today's scheduler already prefers a soon-to-refill subscription by score,
but it does not guarantee it; see [Today](#today-as-built-334e9f7).)

## The model (owner, 2026-12-11)

Three nouns:

```
Subscription   a logged-in account (claude / codex / grok / gemini / …). Belongs to exactly one pool.
Pool           an explicit, named set of subscriptions with its own scheduler.
               Built-in pool `shared` always exists. A newly added subscription lands in `shared`.
Key            a client key. Holds an ordered list of pools to use first; `shared` is always last.
```

Rules:

1. Adding a subscription puts it in `shared`. Nothing else changes for anyone.
2. An operator can move a subscription to another pool, which takes it out of `shared`.
3. A key's pool order defaults to `[shared]`. An operator can put pools in front of it,
   e.g. `[lent, shared]`.
4. A request walks its key's pools in order. The first pool that can serve the request's model
   group serves it. `shared` is the last resort.
5. Inside a pool, that pool's scheduler picks the subscription. This is today's algorithm
   (eligibility gate, perishability score, stickiness), run over that pool's members only.
6. Keys are neutral about who holds them. One key may be one person, many people or a service.
   llmux only sees keys.

## How this plan reads the owner's words

These are readings, not quotes. The owner confirmed all seven on 2026-12-11 (ssot entry 4).

| # | Owner's words | Reading in this plan | Why |
|---|---|---|---|
| R1 | "각각의 key에 전용 pool이 있음" | A pool is named and **several keys may list the same pool**. A key with no extra pools lists only `shared`. | One soma-work bot uses one key per Slack user. Lending one subscription to "the bot" means many keys share one pool. |
| R2 | "아무것도 사용할수 없는게 있을경우 공용 풀을 사용함" | **"Cannot serve" = the pool's scheduler returns `Exhausted` for this request's group**: no member of that group, or every member gated (paused, held by save mode, cooling down after a 429, over its weekly ceiling, login failed). Every request walks from the first pool again, so a subscription that recovers is used again on the next request. | Makes the fallback exact and testable. |
| R3 | (same) | A 429 whose `retry-after` is 5 s or less still **waits on the same subscription**, as today (`SAME_ACCOUNT_WAIT_MAX`). It does not fall back to `shared`. | Keeps prompt-cache locality for a one-second blip. |
| R4 | "스케쥴러는 pool에 할당됨" | Each pool keeps **its own sticky state** per model group: current subscription, Fable-lane current and manual pin. A pool may also set its own **`mode`** (`default` or `round-robin`; absent = the global mode). Weekly ceilings, save mode and probe settings stay global. | Separate sticky state is required, or keys fight over one current subscription (research note, "Two populations, one slot"). A per-pool mode is the plan's reading of "설정된 스케쥴러대로". |
| R5 | "디폴트는 공용 풀" | Keys with no pool entry use the **daemon's default order**. It ships as `[shared]` and an operator can change it, e.g. to `[lent, shared]`. The built-in tenants `local` (keyless loopback) and `legacy` (the shared proxy key), soma-work's shared-key fallback, and keys issued later all follow it. | A bot issues a new key for every new user, and some of its calls fall back to the shared key. Without a daemon default those would skip the lent pool. |
| R6 | (lending, from the 2026-12-10 message, step 3) | A move to a pool may carry an **end time** (`until`: a time, or `reset` = the subscription's next weekly reset minus 1 h). At the end time the subscription is **paused and moved back to `shared`**. It stays out of use until an operator resumes it. | "회수" means out of use. Returning it to `shared` while still active would hand it to everyone. |
| R7 | "용도별로 키를 다르게 쓰니까" | Separate purposes need separate keys. **soma-work today gives each user one key for both bot work and their local Claude Code**, so a pool order on that key applies to both. Splitting them is soma-work work (W13), not llmux. | States the gap plainly. |

## Request path (target)

`client_auth` resolves the key to a `Tenant` (unchanged) →
`forward` reads `tenant.id` (unchanged, forward.rs:1393-1396) →
**new:** look up the key's pool order in config `key_pools[tenant.id]`; if absent, use
`default_pools`; append `shared` if not listed →
**new:** for each pool, `acquire_lease(lane = (group, pool))`. The first `Ok` serves the request.
`Exhausted` moves to the next pool. After the last pool, return 429 with the soonest `retry-after`
over the lanes that were walked →
forward, failover and metering as today. A 429 park inside a lane re-picks inside the same lane first.

The scheduler stays pure: membership is snapshot data (`AccountSnapshot.pool`), and the lane replaces
today's `Option<BackendGroup>` argument. `in_group` becomes `in_lane`. It stays the one candidate
predicate, so selection and the status/TUI order still cannot disagree.

## Configuration (target)

Top-level maps, like `paused_accounts` and `account_limits`. Account entries and client-key entries
stay as they are, so the auth gate and the key store do not change.

```jsonc
"pools":         { "lent": { "mode": "default" } },            // `shared` is implicit
"account_pools": { "claude:L": { "pool": "lent", "until": "reset" } },  // absent = shared
"key_pools":     { "k-1a2b3c4d": ["lent"] },                    // key id (stable across rotate)
"default_pools": []                                             // ships empty = [shared]
```

- **Key id is stable across rotation.** `rotate_client_key` keeps the id and only retires the old
  digest (proxy/server.rs:949-968).
- **Removing a subscription drops its `account_pools`, `paused_accounts` and `account_limits`
  entries.** Today it leaves the last two behind (schema.rs:1433).
- **A pool can be deleted only when empty and no key lists it.**
- **Unknown names** (pool, key or account) in a write are rejected with 400. On load they are kept
  but ignored, with a warning.

## Operator surface (admin key, `/llmux/*`)

| Action | Endpoint (target) | CLI (target) |
|---|---|---|
| Create / delete a pool, set its mode | `POST /llmux/pools` `{name, mode?}` · `POST /llmux/pools/remove` `{name}` | `llmux pool new|rm|mode` |
| Move a subscription (optional end time) | `POST /llmux/pools/assign` `{account, pool, until?}` | `llmux pool assign <account> <pool> [--until reset|<time>]` |
| Set a key's pool order | `POST /llmux/keys/pools` `{id, pools}` | `llmux key pools <id> <pool>…` |
| Set the default order | `POST /llmux/pools/default` `{pools}` | `llmux pool default <pool>…` |
| See it all | `GET /llmux/status`: each account gets `pool` and `pool_until`; new `pools[]` with members and current per group; `GET /llmux/keys`: each key gets `pools` | `llmux status`, TUI accounts tab `pool` column |

All of these go through the existing admin gate (proxy/server.rs:2228) and the read-merge-write
config path, followed by a live re-apply with no restart (as `apply_roster` does).

## Per-key view (later phase)

`GET /llmux/me` with the caller's own key returns that key's pool order, each pool's subscriptions
(masked labels unless admin), weekly remaining and reset, the current subscription per pool, and the
subscription that served the key's last request. No other key or pool is visible. This changes the
control-plane gate, so it needs the #248 allowlist and a security review before merge. It is not part
of the first build.

## Today (as-built, 334e9f7)

- The key decides admission and metering only. `acquire_lease(state, group, &params, scope)` takes no
  identity (forward.rs:1858, 3189-3194).
- There is one sticky current subscription per group, plus a Fable-lane current and a manual pin
  (scheduler/mod.rs:413, 421, 429). The request fast path leases that slot (scheduler/mod.rs:1191-1220).
- The `default` score is `headroom × urgency`, with `urgency = 4 − 3 × (time to reset ÷ 7 days)`
  (select.rs:747-766). A subscription 36 h from its reset scores 3.36× its headroom. The scheduler
  leaves the current subscription only when a challenger scores 1.25× more (select.rs:594-630).
  A subscription with no live weekly window scores 1.0× and is used last (select.rs:764).
- Live, 2026-12-11 on the team's shared daemon: two newly added Claude subscriptions, each at 0–1%
  used and resetting in 10.3 h, and the scheduler already serving one of them. Other Claude
  subscriptions there are at 66–100% used and reset in 55–148 h.
- Paused Claude subscriptions keep their weekly reading. The usage poller takes `healthy` and
  polled-kind accounts, whether paused or not (scheduler/usage.rs:616-623). On a local daemon,
  2026-12-11: a paused subscription at 47% used, resetting in 109 h. Paused Codex subscriptions are
  never probed, so they have no reading.

## Who builds what

- **No change to the auth gate, `ClientKey` or `Tenant`** in the first build. The pool order is a
  config map read in `forward` by the tenant id that already reaches it. The operator endpoints are
  new routes behind the existing admin gate.
- **The per-key view (`/llmux/me`) changes what a non-admin key can read.** That is the auth surface:
  llmux's rule is an agent-written PR with the owner's merge as the security backstop (#22 triage
  notes). It is a separate PR with a security review.

## Acceptance scenarios (first build)

Each scenario is traced layer by layer in [trace.md](account-lending/trace.md) and becomes a contract
test, red first.

1. **New subscription goes to `shared`.** Add subscription S → `GET /llmux/status` shows
   `S.pool = "shared"`, and a key with no pool order is served by S once S scores highest.
2. **Lent first.** Create pool `lent`, assign L (`until: reset`), set key K's order `[lent]` → K's next
   Claude request is served by L, even while a `shared` subscription scores higher. Another key with
   order `[shared]` is never served by L.
3. **Fallback.** Drive L over its weekly ceiling (or park it after a 429 with `retry-after` over 5 s)
   → K's next request is served from `shared` with no 429. When L recovers, K's next request is
   served by L again.
4. **Group miss.** K sends a Codex request and `lent` has no Codex member → served from `shared`.
5. **Per-pool stickiness.** Requests from K (on `lent`) and from J (on `shared`) alternate → neither
   pool's current subscription changes because of the other key.
6. **End time.** The clock passes L's `until` → L is paused and back in `shared`. K is served from
   `shared`. A manual switch to L is refused while it is paused.
7. **Default order.** Set `default_pools = [lent]` → a key with no entry, and the `legacy` and `local`
   tenants, are served by L first.
8. **Pool mode.** Set `lent.mode = round-robin` → inside `lent` the current subscription is kept until
   it is ineligible, while `shared` keeps the global `default` behaviour.
9. **Errors.** Assigning to an unknown pool, ordering an unknown pool, or deleting a non-empty pool
   → 400, and the config is unchanged.

## Constraints

- Scheduler purity (AGENTS.md): pool membership and pool mode enter `select.rs` as snapshot data.
- Config writes are read-merge-write; a running daemon applies them live.
- #248 and #257 apply to the later per-key view, not to the first build.
- This repo is public: no host names, emails or team names in `.prd`.

## Tensions

- **Strict lent-first vs least waste.** The owner chose strict lent-first (2026-12-11). Pool order is
  strict, so a `shared` subscription that resets sooner can expire unused while a key spends its lent
  pool. Inside each pool the least-waste score still decides.
- **Scope wording.** `README.md:266` ("one human using their own accounts") and the 01-spec non-goals
  speak of people. The owner's 2026-12-11 answer: this feature is per key and makes no claim about
  who holds a key. The first build's user-visible docs describe pools per key and change neither
  sentence.
