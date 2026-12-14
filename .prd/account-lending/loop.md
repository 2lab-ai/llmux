# account-lending — convergence loop

SSOT: ./ssot.md (frozen; entries 1–6) · Spec: ../28-account-lending-and-key-pools.md ·
Traces: ./trace.md · Done: ./loop.done.md · Repo: 2lab-ai/llmux

Status: no agent-actionable work — R0–R4 closed (see loop.done.md). Pools per key (#347) and the key
holder's view (#353) are shipped in llmux; soma-work#1659 is merged and waits for the owner's deploy.

## Open rows (owner)

| ID | Work unit | Status | Gate / note |
|---|---|---|---|
| W14 | Stale `paused_accounts` names on the shared host | 🚪 | owner handles by hand (2026-12-12 "Leave paused, I'll handle it") |
| W24 | Shared host: llmux on the current preview + soma-work deploy (ships every main merge since its running commit) | 🚪 | owner chose "Neither for now" (2026-12-14) |

## Waiting on the owner

- Shared host: restart its llmux on the current preview and deploy soma-work main there (owner chose
  "Neither for now" on 2026-12-14; a soma-work deploy ships every merge on main since its running commit).
- Stale `paused_accounts` names on the shared host: owner handles by hand.

## Next

- No agent-actionable work; W14 and W24 wait on the owner.
