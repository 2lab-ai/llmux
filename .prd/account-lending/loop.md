# account-lending — convergence loop

SSOT: ./ssot.md (frozen, entry 3 = owner's design) · Spec: ../28-account-lending-and-key-pools.md ·
Traces: ./trace.md · Evidence: ../research/key-account-binding-2026-12-10.md · Repo: 2lab-ai/llmux ·
Started: 2026-12-10

Status: R1 — readings R1–R7 confirmed by the owner 2026-12-11 (ssot entry 4); external spec review next. No code yet.

## Build facts (measured)

- Code read at `origin/main` 334e9f7 (preview 2026-11-27-0748-334e9f74c91c), the build both
  daemons run (`llmux status`, 2026-12-10 and 2026-12-11).
- The team's shared daemon runs `scheduler.mode = default` with save mode off. On 2026-12-11 it holds
  13 accounts, 7 of them Claude; two new Claude subscriptions (0–1% used, reset in 10.3 h) are being
  served first.
- Rust gate for build rounds: `just check` (fmt + clippy -D warnings + tests).

## R1 — plan on the owner's model

| ID | Work unit | Status | Gate / note |
|---|---|---|---|
| W6 | Owner confirms readings R1–R7 | ✅ | 2026-12-11 "All seven as written" (ssot entry 4); report served locally, sha256 995faaaa… |
| W7 | External review of 28 + trace.md (two engines) | 🔴 | After W6; fix findings in the spec first |
| W8 | Scheduler lanes: `(group, pool)` slots for `current` / `fable_current` / `manual_pin`, `in_lane`, per-pool mode, membership on the snapshot | 🔴 | Contract tests from trace T1, red first; `just check` |
| W9 | Forward: pool order per tenant, walk lanes, retry-after over walked lanes, post-lease pool invariant | 🔴 | depends-on W8; scenarios 2–5, 7 |
| W10 | Config + operator endpoints + CLI + TUI column + docs; `remove_account` drops its per-account entries | 🔴 | depends-on W8; trace T2; scenarios 1, 9 |
| W11 | End time (`until`, `reset`) on the tick | 🔴 | depends-on W10; trace T3; scenario 6 |
| W12 | Per-key view `GET /llmux/me` | 🚪 | Later phase; #248 allowlist + security review; separate PR |
| W13 | soma-work: "my pools" on the `auth` card, admin pool column, separate keys for bot work and local Claude Code | 🚪 | soma-work repo; after W10 ships |
| W14 | Delete orphan `paused_accounts` names on both daemons | 🔴 | Operator step after W10; config only |

## Next

- W6 → W7 → W8.
