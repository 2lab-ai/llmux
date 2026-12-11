# account-lending — vertical traces (written before code)

Spec: [../28-account-lending-and-key-pools.md](../28-account-lending-and-key-pools.md). Code is
written only to these traces; a reason to differ updates this file first (Trace Deviations at the end).
Line references are to `origin/main` 334e9f7 and mark today's code that the change starts from.

## T1 — A request is served from its key's pools (scenarios 1–5, 7, 8)

0. **Client surface.** None new. Claude Code, Codex or soma-work send the key exactly as today
   (`x-api-key`, or Bearer on OpenAI/Gemini paths). The only client-visible differences are which
   subscription serves the request and the activity row's new `pool` field.
1. **API entry.** Any data-plane path (`/v1/*` fallback → `forward_any`, proxy/server.rs:2110;
   Gemini `genai_post`, proxy/server.rs:2357). Auth: `client_auth` (proxy/server.rs:2163), unchanged.
2. **Input.** The key, the model in the body, and the Fable scope from the model. No new client input.
3. **Layer flow.**
   - 3a auth: `x-api-key` → `KeyRegistry::resolve_at` → `Tenant.id` (`k-…`, `local`, `legacy`).
     Unchanged (proxy/keys.rs:205-249).
   - 3b forward: `Tenant.id` → `ForwardContext.tenant` (forward.rs:1393-1396, unchanged) →
     **new** `PoolOrder::for_tenant(&config, tenant)`: `key_pools[id]`, else `default_pools`, then
     `shared` appended if absent → `Vec<PoolId>`.
   - 3c scheduler: for each `PoolId p` in order: `Lane { group, pool: p }` →
     `acquire_lease(state, lane, &params, scope)` (today forward.rs:1858 with `group`) →
     `lease_for_scoped(lane)` reads `current[(group, p)]` or `fable_current[(group, p)]` →
     on a miss, `evaluate_scoped(lane)` → `pick_scoped(snapshot, params, lane, now, scope)`, where
     `in_lane(a, lane) = a.group == lane.group && a.pool == lane.pool`, and the mode is
     `pools[p].mode` or the global `scheduler.mode` → CAS commit into the `(group, p)` slot.
     `Ok(lease)` → serve. `Exhausted` → next `p`.
   - Transformation chain: `x-api-key` → `Tenant.id` → `key_pools[Tenant.id]: [PoolId]` →
     `Lane(group, PoolId)` → `AccountId` (member of `PoolId`) → upstream credential.
4. **Side effects.** In memory: the `(group, pool)` sticky slot can change, as today's per-group slot
   does. Activity and metering events gain `pool`. No config write.
5. **Error paths.**
   - Every lane `Exhausted` → 429 with `retry-after` = the soonest over the walked lanes. Today this
     comes from `classify_exhaustion` per lane.
   - A key whose order lists a deleted pool: the order is filtered on read, `shared` remains, and one
     warning is logged per key.
   - A 429 with `retry-after` of 5 s or less waits on the same subscription; it does not fall to the
     next lane (forward.rs:63).
   - The routing check after the lease (next to forward.rs:1943) also asserts the leased subscription
     is in the lane's pool → 502 on violation (an invariant, not expected).
6. **Output.** Unchanged response. The `x-llmux-*` headers are unchanged in this build.
7. **Observability.** The activity row and raw-io metadata gain `pool`. The `select` log line gains
   `pool`.

Files: src/proxy/forward.rs, src/scheduler/select.rs, src/scheduler/mod.rs, src/proxy/server.rs
(tick over lanes, `trigger_idle_probes`), src/config/schema.rs.

## T2 — An operator moves a subscription and orders a key (scenarios 2, 9)

0. **Client surface.** TUI accounts tab gains a `pool` column; `llmux pool …` and `llmux key pools …`
   CLI commands; the soma-work admin UI is later (W13).
1. **API entry.** `POST /llmux/pools`, `/llmux/pools/remove`, `/llmux/pools/assign`,
   `/llmux/pools/default`, `/llmux/keys/pools`. Admin gate (proxy/server.rs:2228), unchanged.
2. **Input + validation.**
   - `assign {account, pool, until?}`: the account exists; the pool exists or is `shared`; `until` is
     `"reset"` or epoch seconds in the future, at most 30 days away.
   - `keys/pools {id, pools[]}`: a live key id; each pool exists; no duplicates; `shared` allowed
     anywhere (it is appended if absent).
   - `pools {name, mode?}`: kebab-case, at most 32 characters; not `shared`; mode is `default` or
     `round-robin`.
   - `pools/remove {name}`: the pool is empty and no key lists it.
3. **Layer flow.**
   - 3a handler: JSON → command struct.
   - 3b service: validate against a fresh config read → `config::update_path` (read-merge-write,
     config/mod.rs) → write `pools` / `account_pools` / `key_pools` / `default_pools`.
   - 3c apply: `apply_roster`-style live apply (today proxy/server.rs:1160-1183). **New**
     `pool.apply_pools(&account_pools)` sets `AccountState.pool`; slots and pins whose subscription
     left a pool are dropped (as `reload_accounts` does, scheduler/mod.rs:1675-1684); then each lane
     is re-evaluated. `KeyPools` is swapped into `AppState` for `forward`.
   - Transformation chain: `Request.account` → `account_pools[name].pool` →
     `AccountState.pool` → `AccountSnapshot.pool` → `in_lane`.
4. **Side effects.** One atomic config write (tmp + rename). Live state: pool membership and the key
   order table. No restart.
5. **Error paths.** Any validation failure → 400 with the reason, and no config write. A config write
   failure → 500, and live state is unchanged (apply runs only after a successful write).
6. **Output.** 200 `{ok: true, ...the stored entry}`. `GET /llmux/status` shows the new `pool`.
7. **Observability.** One info log per change: `pool assigned account=… pool=… until=…`.

Files: src/proxy/server.rs (routes + handlers), src/config/schema.rs, src/config/mod.rs,
src/scheduler/mod.rs (`apply_pools`), src/cli/ (new `pool` command, `key pools`), src/tui/ (column),
docs/configuration.md, docs/schedulers.md, docs/operational-reference.md.

## T3 — An end time passes (scenario 6)

0. **Client surface.** `llmux status` and the TUI show `lent · until <t>`, then `paused`.
1. **Entry.** The existing 60 s scheduler tick (proxy/server.rs:1414-1420); no HTTP entry.
2. **Input.** `account_pools[name].until`; `"reset"` resolves to the subscription's live weekly
   `resets_at` − 1 h each tick. With no live reading, `"reset"` does not fire, and the status says
   `until reset (no reading)`.
3. **Layer flow.** tick → for each entry whose resolved end time has passed → one read-merge-write
   moves it: `account_pools` entry removed (back to `shared`) and the name added to
   `paused_accounts` → live apply (`apply_pools` + `apply_paused`) → lanes re-evaluated.
4. **Side effects.** A config write and live state change. Requests already in flight finish.
5. **Error paths.** A config write failure → retry next tick, with a warning log. The subscription
   stays ineligible meanwhile, because the gate also checks `until` directly.
6. **Output.** None (background).
7. **Observability.** Info log `pool lend ended account=… pool=…`, and an activity/event entry.

Files: src/proxy/server.rs (tick), src/scheduler/select.rs (gate checks `until`), src/config/*.

## Trace Deviations

None yet.
