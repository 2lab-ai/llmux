# 28 — Lending spare accounts, dedicated accounts, and per-key pools

Status: **planned** — research and plan only, no code (2026-12-10). Not reviewed yet: the external
review runs after the owner's decisions in [Open decisions](#open-decisions), because they change the design.
Original requests (redacted) and frozen scope: [account-lending/ssot.md](account-lending/ssot.md).
Work units: [account-lending/loop.md](account-lending/loop.md).
Prior-art notes: [research/key-account-binding-2026-12-10.md](research/key-account-binding-2026-12-10.md).

## Problem

A team runs a soma-work bot ([team bot]) on a shared-host llmux daemon. Every Slack user of the bot
has their own client key, and the bot runs short of Claude quota. Two asks arrived on 2026-12-10:

1. **Lending.** An operator lends unassigned personal subscription accounts to the bot shortly before
   their weekly refill (36 h or less left). The bot uses the lent accounts first and its own accounts
   only after the lent ones are spent. The loan ends before the refill, and the refilled account goes
   back to waiting for a person. The question asked: *can step 2 ("use the lent accounts first") work?*
2. **Generic structure.** Bind a dedicated subscription to a specific user, add spare accounts freely,
   and let each key holder see which pools and accounts apply to them. Today soma-work only sends a
   key and a request; llmux decides everything, and nobody can see how.

## Answer to "can step 2 work?" (as-built, 334e9f7)

**Mostly yes today, but as a preference, not a guarantee.** It becomes exact with Stage 1 below.

- Lending = adding the account to the daemon's pool. That is live, with no restart
  (`inject-account` / `login/start` → `apply_roster`, server.rs).
- Under `scheduler.mode = default`, an account scores `headroom × urgency`, with
  `urgency = 4 − 3 × (time to 7d reset ÷ 7 days)` (select.rs:747-766). At 36 h to reset the urgency is
  **3.36×**. An account that reset a week ago scores **≈1.0×**.
- The scheduler leaves the current account only when the challenger scores more than 1.25× the current
  (`SWITCH_MARGIN`, select.rs:730, 594-630). A lent account at 36 h with headroom `h` takes over from
  a current account with headroom `c` and urgency `u` when `3.36·h > 1.25·c·u`:
  - Current just reset (`u ≈ 1.0`): the lent account wins when `h > 0.37·c`. This is almost always true.
  - Equal headroom: the lent account wins only when the current resets more than **≈74 h** away.
  - A bot account that itself resets sooner can stay current. Its quota would also be lost at its
    reset, so "least total waste" keeps it. Strict "lent first" does not.
- **Fable traffic** uses `fable_score`, which has a hyperbolic urgency (week ÷ time left, select.rs:770-812):
  4.7× at 36 h. With equal headroom the lent account wins when the current Fable reset is more than **≈45 h** away.
  A challenger with no live Fable window can never take over (select.rs:540-555).
- **Spill to the bot's own accounts:** automatic. A lent account is ineligible at the 7d ceiling
  (`seven_day_max`, 0.99), so selection moves to the next eligible account.
- **Not covered today:**
  - **A lent account with no running weekly window scores 1.0× and is used last** (`None => 1.0`,
    select.rs:764). Only accounts that already have a reset time count as "perishable".
  - **No reclaim timer.** Step 3 is a manual pause or remove before the reset. If it is forgotten, the
    bot keeps draining the account's fresh week once its own accounts are spent.
  - **Scope is the whole daemon.** Every key on that daemon draws from the lent account: the bot's
    per-user keys, those users' local Claude Code (same key), environment keys and admin services.
  - **Two daemons.** An account added to two daemons is scheduled twice, independently.
  - **`round-robin` mode never moves proactively** (select.rs:611-613). Lending only helps after the
    current account is exhausted.

## As-built facts the design rests on

| Fact | Evidence |
|---|---|
| The key is admission and metering only. The scheduler never sees it. | Tenant id kept as `Option<String>` "Counting only" (forward.rs:1393-1396, 405-407); `acquire_lease(state, group, &params, scope)` has no identity argument (forward.rs:1858, 3189-3194) |
| One sticky current account per backend group, plus one for the Fable lane and one manual pin | `PoolState.current`, `fable_current`, `manual_pin` keyed by `BackendGroup` (scheduler/mod.rs:413, 421, 429) |
| The request fast path leases whatever the group slot holds | `lease_for_scoped` reads `state.current.get(&slot)` (scheduler/mod.rs:1191-1220) |
| The only candidate filter is `in_group` | select.rs:437-439, shared by pick, exhaustion and display ordering |
| Accounts carry no label, owner or pool | `AccountConfig { name, credential }` (config/schema.rs:1175-1178); per-account state lives in name-keyed maps `paused_accounts` and `account_limits` (schema.rs:163, 169) |
| Paused Claude accounts are still usage-polled | Poll roster = `healthy && is_polled_kind` (scheduler/usage.rs:616-623); paused accounts are never *probed* (docs/configuration.md:148). So a paused Codex account has no reading. |
| A non-admin key can read nothing on `/llmux/*` | `control && !tenant.admin` → 403 (proxy/server.rs:2228-2232) |
| Removing an account leaves its pause and limit entries | `Config::remove_account` only filters `accounts` (schema.rs:1433-1437) |
| soma-work: one key per Slack user per daemon. Title and summary calls use the thread owner's key. A call with no user or key falls back to the shared key. | soma-work `src/auth/llmux-tenant-keys.ts:247-263, 433-492`; `src/auth/query-env-builder.ts:380-396`; title/summary owner keys in `src/conversation/title-generator.ts:47`, `summarizer.ts:72` |

## Model (target)

Four nouns. Each answers one question a key holder or operator asks.

```
Account   physical  — a subscription login: group (claude/codex/…), quota windows, health
Pool      logical   — a named set of accounts; membership may carry an end time
Policy    logical   — an ordered list of tiers; each tier is one pool + "spill" or "stop"
Key       identity  — a client key → one policy (default policy = [shared])
```

- **Lending** is pool membership with an end time. Example: `lent` pool, account X, ends at
  `reset(X) − 1h`.
- **A dedicated account** is a pool that only one policy references. "Exclusive" also takes the account
  out of the shared pool, on both sides (as in claude-relay-service `accountType=dedicated` and
  sub2api `is_exclusive`).
- **The bot's rule from the Slack message** is the policy `[lent → spill, bot-own → stop]`.
- **Many keys share one policy.** A bot has one key per user, so policy binding cannot be one key per
  dedicated account. soma-work assigns the policy when it issues each user's key.
- **Scheduling stays as-built inside one lane = (group, pool).** Each lane has its own sticky slot, so
  two populations never fight over one current account (with one slot per group the fight would leak
  accounts across keys and thrash the cache; see the research note, "Two populations, one slot"). `acquire_lease` walks the policy's tiers and moves to the next tier only on
  `Exhausted` from a `spill` tier.
- **Visibility:** each key can read only its own view, `GET /llmux/me`. It shows the policy, its tiers,
  each tier's accounts with weekly remaining and reset, the lane's current account, and the account
  that served this key's last request. Emails are masked unless the key is admin. No other key or
  pool is visible.

## Staged plan

| Stage | What | Size | Answers |
|---|---|---|---|
| 0 | No-code recipe (below) | 0 lines | Steps 1–3 by hand, Claude accounts only |
| 1 | Per-account `tier` + `lend_until` (`"reset"` or epoch), applied across the whole daemon | ~150 lines + tests | Step 2 exact (tier before score), step 3 automatic |
| 2 | Pools + policies + key→policy; lanes keyed `(group, pool)` | large: select/mod/forward/server/TUI | Dedicated per user, spare pools |
| 3 | `GET /llmux/me` + soma-work `auth` card section + admin policy column | medium, two repos | "See my logical and physical structure" |

**Stage 0 recipe (works on the current preview):**
1. Log each unassigned Claude account into the daemon, then pause it at once (TUI `p` or
   `POST /llmux/pause-account`). Paused Claude accounts keep their 7-day utilization and reset fresh
   in `llmux status`. [추정] Between login and pause the new account can be picked, but only when
   everything else is gated, because a new account scores 1.0×.
2. To lend: resume an account whose reset is within 36 h and which has headroom left.
3. Before its reset: pause it again. Do not remove it, so next week's readings keep coming.

**Stage 1 rules:**
- `tier` partitions the eligible accounts. The scheduler picks from the lowest-numbered tier that has
  any eligible account, then uses the as-built score and stickiness inside that tier.
- When a lower-numbered tier becomes eligible, the scheduler switches at once (one cache miss).
- `lend_until` makes the account ineligible at the end time, like a pause. `"reset"` resolves to the
  live 7d `resets_at` minus a margin.

## Acceptance scenarios (Stage 1)

1. Lend account L (36 h to reset, 60% left) while the bot's current B has 99% left and just reset →
   the next request is served by L (activity row shows L), and `llmux status` marks L `lent · until <t>`.
2. Drive L to the 7d ceiling → the next request is served by B with no 429. Activity shows the switch.
3. Advance the clock past `lend_until` → L is not selected even if others are gated, and the status
   reads `lend ended`. A manual switch to L is refused.
4. Fable request with L lent → served by L while L's Fable bucket has headroom.

## Constraints

- **#248 (data-plane allowlist):** `/llmux/me` and any per-key read must not open a new forwarded path.
- **#257:** no per-key view built by proxying admin data through a helper.
- **#22:** credential and auth-gate code needs a human implementer plus a security review, so Stage 2
  and Stage 3 auth changes are not agent-only work.
- Scheduler purity (AGENTS.md): pools and tiers enter `select.rs` as snapshot data, not IO.
- This repo is public: host names, emails and team names stay out of `.prd`.

## Open decisions

| # | Decision | Default in this plan |
|---|---|---|
| D1 | "Lent first" as a strict tier, or the existing least-waste score | Strict tier (the operator's rule), score inside the tier |
| D2 | When a dedicated tier is spent: spill to the shared pool, or stop with 429 | Per policy; the default policy stops (prior art fails closed) |
| D3 | A dedicated account leaves the shared pool | Yes |
| D4 | What a non-admin key may see | Pool names, masked account labels, remaining, reset |
| D5 | soma-work uses one key per user for both bot work and local Claude Code | Split into two keys if bot and local use need different policies |
| D6 | Product scope: README and 01-spec say one human's own accounts | Owner decision; see Tensions |

## Tensions

- **Scope.** `README.md:266` says "one human using their own accounts — no credential pooling",
  `docs/remote.md:96` says "not for sharing accounts across people", and the 01-spec non-goals (`.prd/01-spec.md:46-48`)
  say "One human's own accounts". Stage 2 and Stage 3 name per-person policies. The shared-host daemon
  already serves many people's keys from one pool. Stage 1 adds no per-person semantics. Whether the
  stated scope changes is the owner's call, and it is not settled here.
- **Strict priority versus least waste.** Strict "lent first" can let a bot account that resets sooner
  expire unused. The as-built score would have spent it first. D1 picks the operator's rule, and the
  status view should show what the strict rule cost.
