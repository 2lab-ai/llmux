# account-lending — vertical traces (written before code)

Spec: [../28-account-lending-and-key-pools.md](../28-account-lending-and-key-pools.md). Code follows
these traces. If there is a reason to differ, update this file first (Trace Deviations, at the end).
Line references point to `origin/main` 334e9f7 and mark the code each change starts from.
Revision 2 (2026-12-11) adds both engines' review findings and the UI surfaces from ssot entry 5.

## T1 — A request is served from its key's pools (scenarios 1–5, 7, 8, 10)

0. **Client surface.** Nothing new for callers: the key is sent as today. Activity rows gain `pool`.
1. **API entry.** Every data-plane path: the `/v1/*` fallback → `forward_any` (proxy/server.rs:2110),
   and Gemini `genai_post` (proxy/server.rs:2357). `client_auth` is unchanged.
2. **Input.** The key, the model in the body, and the Fable scope. No new client input.
3. **Layer flow.**
   - **3a auth:** unchanged → `Tenant.id` (proxy/keys.rs:205-249).
   - **3b order:** `Tenant.id` → `PoolRouting::order_for(tenant)`, read from the live `Arc` holder in
     `AppState` (not `AppState.config`). The result is `[key:<id>] ++ (key_pools[id] | default_pools)
     ++ [shared]`, normalized: no `shared` in the middle, no duplicates.
     - `local` and `legacy` start at `default_pools`.
     - A pool the order names that no longer exists is dropped, with one warning per key.
   - **3c walk:** `Lane { group: Option<BackendGroup>, pool: PoolId }` per order entry.
     - **Group scope.** `resolve_group` (forward.rs:3254-3280) counts members over the walk's lanes,
       not the whole pool. With none, today's 404 / `on_empty_group` path runs.
     - **Pass 1.** For each lane, skip it when it has no member of `group`, or when
       `heuristic_degraded_mode(lane)` holds. Otherwise `acquire_lease(state, lane, &params, scope)`:
       - It goes through `lease_for_scoped(lane)` → slot `(group.unwrap_or(LEGACY_GROUP), pool)`.
       - On a miss, it calls `evaluate_scoped(lane)` → `pick_scoped(snapshot, params, lane, now, scope)`.
       - `in_lane(a, lane) = in_group(a, lane.group) && a.pool == lane.pool`.
       - The mode is `lane_mode(snapshot, params, pool)`: the pool's mode, else `params.mode`.
       - Commit is a CAS into the lane's slot.
       - `Ok` serves the request. `Exhausted` moves to the next lane.
     - **Pass 2** runs only when pass 1 served nothing. The first lane that has a heuristic-degraded
       candidate serves, through today's degraded path. The sweep's degraded check and
       `degraded_candidate_count` (forward.rs:2899-2928) become walk-wide: all lanes degraded, and
       candidates = the union of the lanes' candidates.
     - **All lanes failed.** One `ExhaustInfo` is built from the walked lanes:
       - If any lane is `CooldownBlocked`, the result is `CooldownBlocked` with the minimum
         `min_expiry`, and `upstream_mandated` taken from that minimum.
       - Otherwise it is `WindowBlocked`, with retry-after = the minimum over lanes of a lane-filtered
         `soonest_reset`. Today `soonest_reset` has no group filter (select.rs:1180-1193).
       - `eligible` is the sum over the walked lanes.
       - Then the two existing outcomes run unchanged (forward.rs:1875-1932): a grace park then 502,
         or 429. After a grace park the walk restarts at the first lane.
     - **R3.** A wait of 5 s or less stays on the same subscription (forward.rs:2807-2816).
   - **3d after the lease:** the served lane travels with the request.
     - `AccountLease` records the lane, captured under the same lock as the lease.
     - The routing invariant (forward.rs:1941-1960) compares that lane: a mismatch is a 500, as today.
     - Every later call uses that lane: `reevaluate_if_current_ineligible` (forward.rs:2729,
       3145-3172), the retry-after exit (2835-2841) and the sweep (2899-2928).
   - **Transformation chain:** `x-api-key` → `Tenant.id` → `PoolRouting.order_for` → `[PoolId]` →
     `Lane(group, PoolId)` → `AccountId ∈ PoolId` → upstream credential.
4. **Side effects.** In memory only: the lane's sticky slot can change. `RequestRouted` and the
   finished-request events gain `pool` (tui/event.rs:201; tui/activity.rs:2275, 2850, 5451).
5. **Error paths.**
   - All lanes failed: the combined outcome described in 3c.
   - No lane in the walk has a member of the group: 404, or the `on_empty_group` fallback.
   - Lease-lane invariant mismatch: 500.
6. **Output.** The response is unchanged.
7. **Observability.** The `select` log line gains `pool`, and so does raw-io metadata.

Files: src/proxy/forward.rs, src/scheduler/{select,mod}.rs, src/proxy/server.rs, src/tui/event.rs,
src/tui/activity.rs.

## T2 — An operator moves a subscription or orders a key (scenarios 9–14)

0. **Client surfaces.**
   - **TUI first dashboard:** a `pool` column. Its label is `global`, the key name (from
     `GET /llmux/keys`), or the pool name, with ` · until HH:MM` when lent.
   - **TUI switcher:**
     - `d` opens a picker: `Global` first, then live keys sorted by name.
     - `Enter` calls `POST /llmux/pools/assign {account, pool}`.
     - `u` calls the same with `until: "reset"`.
     - The row's label changes on the next status refresh. A failed write shows the server's
       message in the status line.
   - **Islands macOS:**
     - The tile's `.contextMenu` (llmux-islands/LlmuxIslands/Dashboard/UsageTiles.swift:147)
       gains a **Pool** submenu: `Global`, each key, and **Until next reset** → each key.
     - The current choice carries a check mark.
     - The action is an `assign_pool` operation through `IslandUsageModel.performOperation`
       (IslandUsageModel.swift:665) → `LlmuxClient.assignPool` → `POST /llmux/pools/assign`.
     - Keys come from `GET /llmux/keys` (admin key, as pause already uses).
   - **Islands Linux:**
     - The same submenu on the account card. The handler is `assign_pool_requested` next to
       `pause_account_requested` (llmux-islands-linux/src/lib.rs:391).
     - The shared operation is `OperationRequest::AssignPool` in llmux-islands-core
       (contract.rs:605 area, client.rs:275 area, reducer.rs:696 area), plus the macOS bridge
       (llmux-islands-macos-bridge/src/lib.rs:577 area).
   - **CLI:** `llmux pool …`, `llmux key pools …`.
1. **API entry.**
   - Writes: `POST /llmux/pools/assign`, `/llmux/pools`, `/llmux/pools/remove`, `/llmux/pools/default`,
     `/llmux/keys/pools`.
   - Reads: `GET /llmux/status`, `GET /llmux/keys`.
   - Auth: the admin gate (proxy/server.rs:2228), unchanged.
2. **Input + validation.**
   - `assign {account, pool, until?}`:
     - The account exists.
     - `pool` is `shared`, `key:<live key id>`, or an existing named pool.
     - `until` is `"reset"` or epoch seconds in the future, at most 30 days away.
   - `keys/pools {id, pools[]}`: a live key; each entry is an existing named pool. `shared` entries
     and duplicates are dropped before storing.
   - `pools {name, mode?}`:
     - The name is kebab-case, at most 32 characters, not `shared`, and not starting with `key:`.
     - The mode is `default` or `round-robin`.
   - `pools/remove {name}`: no member, no key lists it, and `default_pools` does not list it.
3. **Layer flow.**
   - **3a handler:** JSON → command.
   - **3b validate** against a fresh config read → `config::update_path` (read-merge-write).
     - `account_pools[name] = {pool, until?, until_source?}`.
     - `"reset"` is resolved here to `resets_at − 1 h` when a reading exists. Without one it is
       stored as `until_source: "reset"` with no `until`, and the first reading resolves and persists it.
   - **3c apply:** `pool.apply_pools(&pools, &account_pools)` → `AccountState.pool` and the pool modes.
     - Slots and pins whose subscription left a lane are dropped.
     - The `PoolRouting` `Arc` is swapped, then the lanes are re-evaluated.
     - The same apply runs at boot (proxy/server.rs:450-451) and in `apply_roster`
       (proxy/server.rs:1176-1183).
     - `eval_groups` becomes `eval_lanes` at boot, at the save-mode toggle (614-616), in
       `apply_roster`, at startup (1324-1335) and on the tick (1419-1448).
   - **Transformation chain:** `Request.account` → `account_pools[name].pool` → `AccountState.pool`
     → `AccountSnapshot.pool` → `in_lane`. `Request.until` → resolved epoch → `AccountState.lend_until`
     → the gate reason `LendEnded`.
4. **Side effects.** One atomic config write, then a live apply with no restart.
   - Removing an account drops its `account_pools`, `paused_accounts` and `account_limits` entries
     (schema.rs:1433).
   - Revoking or removing a key returns its `key:<id>` members to `shared`.
5. **Error paths.** A validation failure is a 400 with the reason, and nothing is written. A write
   failure is a 500, and live state is unchanged.
6. **Output.** 200 `{ok: true, entry}`.
   - Status adds per account: `pool`, `pool_label`, `pool_until`.
   - Status adds `current_by_lane` (e.g. `"claude/key:k-1a2b3c4d": "<account>"`) and
     `pools[]` `{name, mode, members}`.
   - `current` and `current_by_group` stay the `shared` lane.
   - `GET /llmux/keys` adds `pools`.
7. **Observability.** Each change logs one info line: `pool assigned account=… pool=… until=…`.

Display agreement (scenario 8):
- `tui/view.rs:246-276` rebuilds lane slots and pool modes from `current_by_lane` and `pools[]`.
- The order the TUI, status and dashboard show is per-lane blocks, each from
  `group_selection_order(lane)`. Readers: tui/triage.rs:100, 413; tui/ui.rs:4426-4436, 7981, 8522,
  8567; dashboard.rs:452, 1775, 1996-1997, 2074, 2332-2337, 2742.
- Manual switch (usage_controls.rs:1759-1762, `switch_to_checked` scheduler/mod.rs:1370-1428)
  pins the target's own lane, `(group, target.pool)`.

Files: src/proxy/server.rs, src/config/{schema,mod}.rs, src/scheduler/mod.rs, src/cli/ (new
`pool`, `key pools`; cli/accounts.rs:189 status), src/tui/{view,triage,ui,mod}.rs, src/dashboard.rs,
src/proxy/usage_controls.rs, llmux-islands/…, llmux-islands-core/…, llmux-islands-linux/…,
llmux-islands-macos-bridge/…, docs/{configuration,schedulers,operational-reference}.md.

## T3 — A loan's end time passes (scenario 6)

0. **Client surface.** The status, TUI and Islands show `until HH:MM`, then `paused · global`.
1. **Entry.** The 60 s tick (proxy/server.rs:1414-1420). No HTTP entry.
2. **Input.** `AccountState.lend_until`, the stored absolute epoch. A pending `until_source: "reset"`
   resolves on the first reading and is persisted once; after that, readings never move it.
3. **Layer flow.**
   - From `now >= lend_until`, the gate returns `LendEnded`. It is a hard failure, added to
     `hard_failure()` (select.rs:90-98) and the pin path's `hard_blocked` (select.rs:501-505). The
     lease fast path, commits and pins all refuse the subscription.
   - Next, the tick runs one read-merge-write: remove the `account_pools` entry and add the name to
     `paused_accounts`. Then the live apply runs, and the lanes are re-evaluated.
4. **Side effects.** A config write and a live state change. In-flight requests finish.
5. **Error paths.** A failed write is retried on the next tick with a warning. `LendEnded` keeps the
   subscription out of use meanwhile.
6. **Output.** None (background).
7. **Observability.** Info log `pool lend ended account=… pool=…` and a dashboard event.

Files: src/proxy/server.rs (tick), src/scheduler/{select,mod}.rs, src/config/*.

## T4 — A key holder reads their own pools (`GET /llmux/me`, W12)

0. **Client surface.** `llmux me` (CLI; in remote mode it sends the configured remote key), and
   soma-work (T5). Output: the key's name, then each pool in walk order with its subscriptions.
1. **API entry.** `GET /llmux/me`. Auth: any live issued key (`default` or `admin`) or the legacy
   proxy key. Keyless loopback (`local`) → 403 (no identity; also keeps a browser page on the
   keyless port from reading it, #247). `client_auth` (proxy/server.rs, `is_control_plane`) admits
   exactly `GET /llmux/me` for a non-admin key; every other `/llmux/*` path keeps the admin gate.
2. **Input.** None beyond the key. No query parameters (a key can never ask about another key).
3. **Layer flow.**
   - 3a auth: `x-api-key` / Bearer → `Tenant` (unchanged).
   - 3b order: `PoolRouting::order_for(tenant.id)` → `[key:<id>, …extras, shared]` (W16, unchanged).
   - 3c view: one pool snapshot read; for each pool in the order, its members (accounts with
     `pool == p`), grouped by backend group, in config order. Per member: a label (admin key: the
     account name; non-admin key: `<group> #<n>`, n = position in that pool's member list, so no
     email or account name reaches a non-admin key), plan tier, weekly used fraction and reset time,
     state (`ready` / `active` / `paused` / `cooling down` / `loan ended` / `login failed`), whether
     it is that lane's current, and the loan end time when set. Pool label as elsewhere (`global`,
     the key's name, the pool name) and its mode.
   - 3d last served: the most recent finished request of this tenant (activity hub, in memory):
     time, model group, pool label, and the member label by the same rule as 3c.
   - Transformation chain: `x-api-key` → `Tenant.id` → `order_for` → `[PoolId]` →
     members (`AccountSnapshot.pool == PoolId`) → masked member rows → JSON.
4. **Side effects.** None (read-only).
5. **Error paths.** Keyless → 403. Revoked/suspended key → 401 (existing). Unknown path under
   `/llmux/me/*` → 404 with the admin gate unchanged.
6. **Output.** 200 `{key: {id, name}, order: [{pool, label, mode, members: [{label, group, plan,
   used, resets_at, state, current, until}]}], last_served: {at, group, pool_label, member} | null}`.
   Never: tokens, emails (non-admin), other keys, other pools, account names (non-admin).
   For a non-admin key: `plan` is a known plan word or null; only the caller's own key name is
   resolved; a `last_served` from a pool no longer in the caller's order keeps `at` and `group`
   with `pool_label` and `member` null (rev 11).
7. **Observability.** None beyond the existing request log line.

Files: src/proxy/server.rs (route, gate carve-out, handler), src/cli/ (`me`), docs
(operational-reference.md, remote.md), tests.

## T5 — soma-work shows a person their pools (W13)

0. **Client surface.** Slack `auth` card, read-only overview: a "내 구독 풀" section for the viewer —
   pool order, each pool's subscriptions with remaining and reset, which one served last. The
   `key` DM adds the same summary under the key details. Nothing for admins changes.
1. **Entry.** The existing `auth` topic (src/slack/z/topics/auth-topic.ts) and `key` DM
   (src/auth/llmux-key-info.ts), in llmux mode only.
2. **Input.** The viewing Slack user's id → `userTenantKey(userId)` (existing).
3. **Layer flow.** user id → tenant key (existing) → `GET {baseUrl}/llmux/me` with that key
   (new client call next to the existing ones in src/auth/llmux-client.ts) → render rows
   (Block Kit, Korean source strings + en catalog entries).
4. **Side effects.** None.
5. **Error paths.** Not llmux mode, no key, or a daemon without `/llmux/me` (404) → the section is
   left out with one plain line ("이 llmux는 풀 보기를 지원하지 않습니다" / key missing). Never falls back
   to the admin key.
6. **Output.** The card/DM sections. 
7. **Observability.** Existing logging; the tenant key stays redacted.

Files (soma-work): src/auth/llmux-client.ts, src/slack/z/topics/auth-topic.ts,
src/slack/auth/builder.ts, src/auth/llmux-key-info.ts, packages/common/src/i18n-catalog/en-text.json,
tests.

## Trace Deviations

- **2026-12-14, rev 12 (W13, soma-work, code + review):**
  - MODIFIED T5 0: the "내 구독 풀" section renders only on an `auth` card in the viewer's own DM with
    the bot (and in the `key` DM); anywhere else one pointer line. Why: a card in a channel would show
    one person's pools to everyone there, and Refresh by another person would swap in theirs. A slash
    `/z auth` in a two-person DM is safe because slash replies are always ephemeral (pinned by a test).
  - MODIFIED T5 2: input is `storedTenantKey(userId)` — reads the store only; viewing never issues,
    rotates or retires a key. With no key yet: one line, no section. The `key` DM keeps its own path.
  - MODIFIED T5 5: 401/403 from the key → a "rejected" line; an older daemon's admin-gate 403 or a 404
    → "이 llmux는 풀 보기를 지원하지 않습니다"; a null `last_served.pool_label` → "지금 순서에 없는 풀".
    The `key` DM summary is capped like the card and its read times out after ~2 s.
  - ADDED files beyond T5's list: src/auth/user-tenant-key.ts, src/auth/llmux-tenant-keys.ts,
    src/slack/commands/auth-handler.ts, src/slack/auth/capacity.ts, src/slack/auth/actions.ts,
    src/slack/z-settings-actions.ts, docs/commands{,.ko}.md.

- **2026-12-14, rev 11 (W12 review, trinity R2 unanimous):** MODIFIED T4 6 — a non-admin key's
  `last_served` from a pool no longer in its order nulls `pool_label` and `member` (the member number
  would otherwise track a pool it can no longer read); `plan` limited to known plan words; only the
  caller's own key name resolved. Tests: `last_served_from_a_pool_no_longer_walked_names_neither`,
  `a_default_key_never_reads_another_keys_name`, `a_default_key_reads_only_known_plan_words`.

- **2026-12-14, rev 10 (W12, code):**
  - ADDED files beyond T4's list: src/proxy/key_view.rs (pure view), src/dashboard.rs (a per-tenant
    last-served record in the hub — the activity fold drops `pool`, and its ring is shared by all keys).
  - MODIFIED T4 3d: `last_served` counts only requests a subscription served with status < 400;
    `member` is null when that subscription has since left the pool.
  - MODIFIED T4 3c states: added `spent` (weekly or Fable ceiling) and `stale`; save mode reads `paused`.
  - MODIFIED T4 3c labels: `#n` numbers the whole pool list after grouping (`claude #1, #2, codex #3`).
  - ADDED T4 5: explicit 404 routes under `/llmux/me/` (an admin request there used to fall through
    to the upstream forward).
  - MODIFIED T4 1: the key travels as `x-api-key` only (Bearer is limited to Responses, `/v1/models`
    and Gemini paths, ingress.rs:68). T5 sends `x-api-key`.

- **2026-12-11, rev 9 (merge-gate review, code):**
  - ADDED T1 3c/3d: the lease fast path and the commit refuse an account that is not a member of the
    lane (`NotInLane`; the lease falls back to a selection pass, no pin waives it). The routing
    invariant also checks that the leased account's pool, recorded under the lease's lock, is the
    lane's pool (500).
  - MODIFIED T1 3c pass 2 (before: the degraded pick of a lane ranked for its unswept candidate could
    return an account this request had 429'd; after: a degraded lane's pick prefers a candidate this
    request has not 429'd while one exists).
  - MODIFIED T1 3c "all lanes failed" (before: the soonest park's mandate, the first lane's on a tie,
    and that park as retry-after; after: a tie goes to the mandated park, and a mandated answer's
    retry-after is the soonest honest wait over every walked lane, window resets included). The
    non-mandated (grace park / 502) answer and every one-lane answer are unchanged.
  - REMOVED the retry-after of a lease refusal: every caller answered with the lane's own recovery.
  - MODIFIED T3 5: a tick whose edit changes nothing writes and re-applies nothing (so does any pool
    write); a due loan whose account the config no longer lists is warned about once and stays
    refused; a due loan whose entry the file no longer holds (hand edit, older binary) is re-applied
    live from the file, still without a write.
  - MODIFIED scenario 3 (poll): a warm current that a poll puts over its ceiling keeps serving until
    the next evaluation tick (at most a minute), as a warm `shared` current does; response headers
    still move it at once.
  - MODIFIED rule 4 / T2 (before: only named pools set a mode, and rev 4 removed `llmux pool mode`;
    after: a key's own pool may set one too, stored as `pools["key:<id>"] = {mode}`):
    `POST /llmux/pools/mode {pool, mode}` (`default`, `round-robin`, or `null` to follow the
    scheduler) for named and key pools, `shared` refused (it follows `scheduler.mode`);
    `llmux pool mode <pool|key:<id or name>> <default|round-robin|follow>`; revoking a key drops the
    entry; `pools[]` shows a key pool's mode and lists a key pool that has a mode but no member.

- **2026-12-11, rev 8 (W21, code):** MODIFIED T2 0 TUI (before: `Global` then live keys; after: also
  named pools, plus a `Pool…` item in the right-click account menu that opens the same picker). Key
  names come from the dashboard document's `client_keys`, as in Islands (rev 7).

- **2026-12-11, rev 7 (W22, code):**
  - MODIFIED T2 0 Islands: the key list comes from the dashboard document's `client_keys` (built from
    the same key list as `GET /llmux/keys`), so no new fetch; tile field `pool_until_ms` (ms, like the
    other UI times).
  - ADDED: a refused `/llmux/pools/assign` shows the daemon's `error.message` (sanitized in Rust; the
    account name masked for this operation even with anonymity off) — the one exception to "daemon
    error bodies never reach the screen".
  - ADDED: a named-pool member shows that pool as a checked, disabled row in the menu.

- **2026-12-11, rev 6 (W20, code):**
  - MODIFIED T3 2: a pending `reset` resolves on the tick (within ~60 s of a reading), in the same
    config write as expiry; a first reading less than 1 h before the reset ends the loan in that write.
  - MODIFIED T3 3: the pause is applied before membership, so the subscription is never shared and
    unpaused in between. The dashboard event is a hub note, not a new activity variant.
  - ADDED: one config-write lock (`config::write_lock`) over every in-process read-merge-write —
    the tick became a background writer, so operator writes could otherwise be lost.

- **2026-12-11, rev 5 (W18, code):**
  - MODIFIED T2 "Display agreement" (before: per-lane blocks for every order; after: `accounts`
    order = legacy `selection_order` over `shared` members, then one block per non-shared lane
    headed by `pick_in`; with no pools it equals the 334e9f7 order exactly). Why: users without pools
    must not see a reorder.
  - ADDED: `lend_until` on account state (display now; W20 gates on it); `R` reload in the local TUI
    re-applies pauses, limits and pools.

- **2026-12-11, rev 4 (W19, code):**
  - ADDED refusals: `until` with `shared`; `global` as a pool name (it is a CLI alias of `shared`);
    `until: "reset"` less than 1 h before the reset (nothing left to lend). The TUI `u` key and the
    Islands "Until next reset" show that 400 message.
  - MODIFIED T2 3b: an expired weekly reading counts as no reading (only `until_source` is stored).
  - ADDED `default_pools` to the status read; `GET /llmux/keys` `pools` comes from the live routing.
  - MODIFIED T2 4: revoking or removing a key also drops its `key_pools` entry and its `key:<id>`
    assignments in the same config write (spec rule 6 holds either way).
  - MODIFIED T2 5: a body that fails to parse is 400 (axum's default was 422).
  - REMOVED `llmux pool mode` (spec CLI row): `llmux pool new <name> --mode …` updates an existing pool.

- **2026-12-11, rev 3 (W17, code):**
  - MODIFIED T1 3c sweep check (before: "all lanes degraded"; after: the walk is locked out when at
    least one lane is degraded and no lane can serve normally; a lane with nothing leasable neither
    triggers nor blocks it). Why: under the literal rule a lent setup whose shared lane is
    window-blocked hammered without pacing. With one lane it equals today's check. forward.rs:3376.
  - MODIFIED T1 3c pass 2 (before: the first lane with a degraded candidate; after: the first degraded
    lane that still has a candidate this request has not 429'd, else the first degraded lane). Why: a
    burst across lanes otherwise re-hammered the first lane and never paced. forward.rs:3270.
  - ADDED behaviour with only `shared`: the window-blocked retry-after counts only the lane's own
    accounts (other groups' resets no longer count), and the save-cutoff cap applies on both lease
    paths. No existing test changed.
  - MODIFIED T1 7 (before: `pool` on the `select` log line; after: on the `routing:` line — no
    `select` line exists).

- **2026-12-11, rev 2 (review, before code):**
  - MODIFIED T1 3b (before: `shared` allowed anywhere; after: always last).
  - MODIFIED T1 3c (before: the walk ended in a plain 429; after: two passes and a combined outcome).
  - MODIFIED T1 5 (before: invariant → 502; after: 500).
  - MODIFIED T3 (before: `reset` recomputed every tick; after: resolved once and stored).
  - ADDED T1 3d, the T2 UI surfaces, key lifecycle, and display agreement.
