# Key → account binding: prior art and llmux's selection state (read 2026-12-10)

Supporting evidence for [28](../28-account-lending-and-key-pools.md). Gateway sources were read as
shallow clones at the commits named below; Portkey's hosted product from its docs.

## Gateways

| Gateway (commit) | Shape | Dedicated set exhausted | Sticky | Key holder sees |
|---|---|---|---|---|
| claude-relay-service (71117dd) | `ApiKey` has one slot per platform: account id or `group:<id>`; unbound keys use accounts with `accountType=shared` | Fails: 403 `upstream_rate_limited` / 503 `dedicated_account_unavailable`; spill only with `CLAUDE_DEDICATED_ACCOUNT_FALLBACK=true`, never on rate limit (`src/services/relay/claudeRelayService.js` L519-547) | Global session hash (from `metadata.user_id`) → account, 1 h TTL; dedicated binding is checked first | Its bound account id; window details only when dedicated |
| sub2api (741c287) | `User.AllowedGroups`; `APIKey.group_id` → `Group` ↔ `Account` (many-to-many, with priority); dedicated = `is_exclusive` group | `ErrNoAvailableAccounts`; up to 10 switches inside the group, no spill | `sticky_session:{groupID}:{hash}` — per group | Groups only, no accounts |
| new-api (7572c75) | `User.group`, `Token.group` (or `auto`); `Ability{group, model, channel, priority, weight}` | Lower priority tiers in the same group, then the next `auto` group with `cross_group_retry` | Affinity rules; `strict` fails with 503 | Usable groups and ratios |
| LiteLLM (ec9cde3) | `VirtualKey` → `Team` → deployments; team deployments replace global ones of the same name | Explicit `router_settings.fallbacks`, `budget_fallbacks` | Opt-in deployment affinity | `/key/info`: models, spend, budgets |
| CLIProxyAPI (8aaf875) | Flat key list; no per-key account mapping. Requests target a credential by model prefix. | — | Session affinity off by default | — |
| Portkey gateway (669825c) | Per-request config tree of targets with `fallback` / `loadbalance` / `conditional`; hosted: one default config per API key | Fallback on configured status codes | — | — |

Common pattern:
1. Key → group/team → account set, plus a shared pool.
2. Exclusivity runs both ways: the dedicated account also leaves the shared pool.
3. An exhausted dedicated set fails closed by default. Spill is always explicit and opt-in.
4. Stickiness runs after the binding and stays inside the chosen group.
5. Key holders see their group and limits; only claude-relay-service shows a bound account.

## Two populations, one slot (why llmux needs lanes, not a filter)

If an allowed-account filter were added inside `pick_scoped` while `current` stays one slot per
`BackendGroup` (scheduler/mod.rs:413), then:

- **Leak.** The fast path leases whatever the slot holds (scheduler/mod.rs:1191-1220). Key B is served
  by key A's dedicated account whenever A wrote the slot last.
- **Thrash.** Alternating populations fail the fast path and commit a switch on every request.
  `SWITCH_MARGIN` no longer damps anything, and both lose prompt-cache locality.
- **The 60 s tick.** It evaluates with no key (proxy/server.rs:1414-1420) and pulls the slot back to
  the default population.
- **Per-group mode flags.** `headers_only_mode` and `heuristic_degraded_mode` are computed over the whole
  group. A population whose own accounts are all stale gets a 429 while another population has one fresh account.
- **Exhaustion and retry-after.** These are computed over the wrong population. `soonest_reset` is not
  even group-scoped today.
- **Manual pin.** It is keyed per group, so a pin on a dedicated account drags every key onto it.

Therefore the sticky slot, the Fable slot and the pin are keyed by `(group, pool)`. Membership lives
on the account snapshot, and `in_group` becomes an in-lane check, so selection and the status order
keep sharing one predicate. Lease, commit and the post-lease invariant
(next to the group check, forward.rs:1943) check membership too.

## Call sites a lane argument reaches

Per-request: `acquire_lease` (forward.rs:1858, 3189); re-check after the response (forward.rs:2729).
Group-wide: save-mode toggle, roster reload and startup evaluate (proxy/server.rs); the 60 s tick
over `eval_groups`; operator manual switch (`switch_to_checked`, scheduler/mod.rs). The idle probe and
the usage refresh read credentials directly and never lease. The Claude Agent SDK, Responses, Gemini
and Claude Code harness requests all pass through `acquire_lease`.
