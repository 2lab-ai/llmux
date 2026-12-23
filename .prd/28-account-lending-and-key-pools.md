# 28 — Explicit pools: subscriptions in pools, keys choose pool order

Status: **shipped (llmux)** — pools, the walk, operator surfaces (TUI, Islands, CLI, HTTP) and loan end
since 2lab-ai/llmux#347 (2026-12-11); the key holder's own view `GET /llmux/me` + `llmux me` since #353
(merged 2026-12-14, preview 2026-12-14-0745). This document records the implemented llmux contract,
not a future target. The soma-work display (2lab-ai/soma-work#1659) is merged; its deploy to the shared
host is deferred by the owner (2026-12-14).
Original requests and frozen scope: [account-lending/ssot.md](account-lending/ssot.md).
Traces (written before code): [account-lending/trace.md](account-lending/trace.md).
Work units: [account-lending/loop.md](account-lending/loop.md).
Prior art and the as-built selection state: [research/key-account-binding-2026-12-10.md](research/key-account-binding-2026-12-10.md).

## Problem

llmux has one pool per backend group, and every key draws from it. A key cannot be given its own
subscriptions, and nobody can see which subscriptions a key may use. The trigger is a team that
lends subscriptions shortly before their weekly refill and wants them spent first by a chosen key.

## The model

```
Subscription   a logged-in account. Belongs to exactly one pool. New ones land in `shared` (global).
Pool           an explicit set of subscriptions with its own scheduler state.
               `shared` always exists. Every live key K has its own dedicated pool `key:K`.
               An operator may also create named pools that several keys list (R1).
Key            a client key. Uses its dedicated pool first, then its extra pools, then `shared`.
```

1. **Membership.** A subscription is global (`shared`), in one key's dedicated pool, or in a named
   pool, and only ever in one of them. Moving it out of `shared` takes it out of global use.
2. **Order for key K:**
   - The order is `key:K`, then `key_pools[K]` (or `default_pools` when K has no entry), then `shared`.
   - Any `shared` or duplicate in the middle is dropped on write and on load, so `shared` is always
     last, exactly once.
   - The built-in tenants `local` and `legacy` use `default_pools`, then `shared`. `default_pools`
     ships empty (R5).
3. **Walk.** A request walks its order; trace T1 has the exact rules.
   - Lanes with no member of the request's group are skipped.
   - On the first pass, lanes whose members are all parked by a 429 without a `retry-after` header are skipped.
   - `Exhausted` moves to the next lane.
   - Only when every lane fails does the request get today's outcomes, computed over all walked
     lanes: a short in-request grace park then 502, or 429 with the soonest honest retry-after.
   - A wait of 5 s or less stays on the same subscription (R3).
   - Every request starts again from its first lane, so a recovered subscription is used again.
4. **Scheduler per pool.**
   - Each `(group, pool)` lane keeps its own sticky current, Fable current and manual pin.
   - A pool may set `mode` (`default` / `round-robin`); otherwise it uses the global mode.
   - Weekly ceilings, save mode and probes stay global (R4).
5. **Loan end.**
   - An assignment may carry an end time: an epoch, or `reset`.
   - `reset` is resolved **once** to an absolute time: the subscription's weekly reset minus 1 h.
     This happens at assignment, or at the first reading if there is none yet. The resolved time is
     stored, and later readings never move it.
   - At the end time the subscription is paused and returned to `shared` (R6). It is refused
     selection from that moment, even if the config write is late.
6. **Key lifecycle.** A revoked or removed key's dedicated subscriptions return to `shared`, unpaused.
   A suspended key keeps them.

**Confirmed readings** (owner, 2026-12-11, ssot entry 4):
- R1: several keys may list one named pool.
- R2: "can't use" means the lane is `Exhausted` for the request's group.
- R3: a wait of 5 s or less stays put.
- R4: per-pool sticky state and optional mode.
- R5: the default order is changeable and starts empty.
- R6: at loan end the subscription is paused and returned to `shared`.
- R7: separating a person's bot key from their personal key is soma-work work.

## Where the operator sets and sees it

The [web console](30-web-console.md) adds the same assignment and loan
semantics to **구독**. An administrator or account manager assigns one
subscription to a client key, named pool or shared, or edits the ordered
extra pools on a key. A grant of web access never changes that order.


| Surface | See | Set |
|---|---|---|
| TUI first dashboard | A `pool` column on every subscription row: `global`, the key's name or a pool name, plus `until 09:00` while lent with an end time. The compact list, used on short terminals, names the pool of lent accounts only | — |
| TUI switcher (`s`) and right-click account menu | The same column | `d` in the switcher, or `Pool…` in the right-click menu, opens a picker of `Global`, every live key by name, and the named pools. `Enter` assigns; `u` assigns until the next reset. |
| llmux Islands (macOS, Linux) | A check mark on the current choice | Right-click a subscription → **Pool** → `Global` or a key name; **Until next reset** → a key name |
| CLI | `llmux status` shows the pool | `llmux pool assign <account> global|key:<key>|<pool> [--until reset|<time>]`, `llmux key pools <id> <pool>…`, `llmux pool new|rm|mode|default` |
| HTTP (admin key; an account-manager key may assign and order, [31](31-islands-key-access.md)) | `GET /llmux/status`: per account `pool`, `pool_label`, `pool_until`; `current_by_lane`, `pools[]` (`current` / `current_by_group` stay the `shared` lane); `GET /llmux/keys`: `pools` per key | `POST /llmux/pools/assign`, `/llmux/pools`, `/llmux/pools/mode`, `/llmux/pools/remove`, `/llmux/pools/default`, `/llmux/keys/pools` |

Screens lead with global and the keys, as the owner described; named pools also appear in the TUI picker, and an Islands tile in a named pool shows it as a checked, disabled row.

## Acceptance scenarios

Each scenario becomes a contract test that starts red. Scenarios 11–14 are client and live receipts.

1. A new subscription is `global` (`pool: "shared"`). A key with no assignments is served from it.
2. Assign L to `key:K`. K's next request is served by L, even while a `shared` subscription scores
   higher. Another key J is never served by L.
3. L reaches its weekly ceiling (from headers or a poll), or gets a 429 with `retry-after` over 5 s.
   K's next request is served from `shared` with no 429. Once L recovers, K's next request is served by L again.
   A ceiling seen only by a poll takes effect at the next evaluation tick (at most a minute), as it
   does for a `shared` current today (trace rev 9).
   - **3b.** L gets a 429 with no `retry-after`. K is served from `shared` at once, with no 502 and
     no 8 s pacing on L.
4. K sends a Codex request and `key:K` has no Codex member, so `shared` serves it. If no lane in K's
   walk has a Codex member at all, today's no-account outcome applies (404 or the group fallback),
   not a 429.
5. K (on `key:K`) and J (on `shared`) alternate requests. Neither lane's current changes because of
   the other key.
6. L's end time passes. L is refused at once, then paused and returned to `shared`. A manual switch
   to L is refused. A restart after the weekly reset does not extend the end time.
7. With `default_pools = [lent]`, a key with no entry, the `legacy` tenant and keyless loopback are
   all served by `lent` first.
8. `lent.mode = round-robin` applies inside `lent` only. The status and TUI order for that lane
   match what the selector picks.
9. These writes return 400 and leave the config unchanged: an unknown pool or key; deleting a pool
   that is non-empty, or that a key or `default_pools` lists. A key order written as `[shared, lent]`
   is stored as `[lent]`.
10. After a daemon restart, scenarios 2 and 7 hold with no new writes.
11. **TUI:** the first dashboard shows `global` or the key name on every row. `d`, then a key, then
    `Enter` moves the row, and the column changes on the next refresh.
12. **Islands (macOS):** right-click a tile → Pool → a key moves the subscription. Reopening the
    menu shows the check mark on that key.
13. **Islands (Linux):** the same, from the account card's menu.
14. **Worked example (owner, ssot entry 5):** on the team's shared daemon, the two Claude
    subscriptions that reset in about 10 hours go to the dedicated pool of the key `Z`. Z's next
    request is served by one of them, and the TUI shows `Z` on both rows.

## Constraints

- **Scheduler purity** (AGENTS.md): membership and pool modes enter `select.rs` as snapshot data.
- **Live routing state:** pool routing (key orders, default order, live key set) is a live `Arc`
  holder in `AppState`, swapped after every write. `AppState.config` is a per-clone boot snapshot
  (proxy/server.rs:226-232).
- **When membership is applied:** at boot (next to proxy/server.rs:450-451) and in `apply_roster`.
- **Config writes** are read-merge-write. An older binary that writes the config drops the four new
  maps; docs/operational-reference.md says so.
- **#248 and #257** apply to the later per-key view (`GET /llmux/me`), not to this build. This build
  does not change `client_auth`, `ClientKey` or `Tenant`.
- **Public repo:** no host names, emails or team names in `.prd`.

## Today (as-built, 334e9f7): why lanes, not a filter

- The scheduler never sees the key. `acquire_lease(state, group, &params, scope)` takes no identity
  (proxy/forward.rs:1858, 3189-3194).
- There is one sticky slot per group (scheduler/mod.rs:413, 421, 429), and the fast path leases it
  (scheduler/mod.rs:1191-1220). A filter alone would leak one key's dedicated subscription to another
  key and thrash the cache; see the research note.
- `default` scores `headroom × (4 − 3 × time-to-reset / 7 d)` (select.rs:747-766). A subscription
  10 h from reset already tends to win, but nothing guarantees it.

## Tensions

- **Strict order vs least waste.** The owner chose strict order. A `shared` subscription that resets
  sooner can expire unused while a key spends its dedicated pool.
- **Scope wording.** `README.md:266` and the 01-spec non-goals speak of one human. The owner's answer
  (ssot entry 3) is that the feature is per key and neutral about who holds a key. Neither sentence changes.
