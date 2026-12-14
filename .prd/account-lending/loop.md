# account-lending — convergence loop

SSOT: ./ssot.md (frozen; entries 1–5) · Spec: ../28-account-lending-and-key-pools.md ·
Traces: ./trace.md · Evidence: ../research/key-account-binding-2026-12-10.md ·
Repo: 2lab-ai/llmux · Branch: feat/key-pools-me · Started: 2026-12-10

Status: R4 — the key holder's own view. R0–R3 closed, see loop.done.md (first build shipped in #347).

## Build facts (measured)

- Gate: `just check` (fmt + clippy -D warnings + tests); final #347 suite 2413 passed.
- Code base: `origin/main` 67b023bd6117 (preview 2026-12-11-1344), the build both daemons run.
- soma-work: its own repo gates (read its CLAUDE.md); Korean UI strings need en catalog entries.

## R4 — the key holder sees their pools (ssot 1: "각각의 키 … 논리적 구조와 물리적 구조를 이해할수 있고")

| ID | Work unit | Status | Gate / note |
|---|---|---|---|
| W12 | `GET /llmux/me` (trace T4) + `llmux me` CLI | 🔴 | widens what a non-admin key reads → PR is merged by the owner after review |
| W13 | soma-work: the `auth` card and the `key` DM show "my pools" from `/llmux/me` (trace T5) | 🔴 | depends-on W12 contract; soma-work repo |
| W14 | Stale `paused_accounts` names on both daemons | 🚪 | owner handles by hand (2026-12-12 answer "Leave paused, I'll handle it") |

## Next

- W12 → review → PR (owner merges) → W13.
