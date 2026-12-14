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
| W12 | `GET /llmux/me` (trace T4) + `llmux me` CLI | 🟡 | widens what a non-admin key reads → PR is merged by the owner after review |
| W13 | soma-work: the `auth` card and the `key` DM show "my pools" from `/llmux/me` (trace T5) | 🟡 | depends-on W12 contract; soma-work repo |
| W14 | Stale `paused_accounts` names on both daemons | 🚪 | owner handles by hand (2026-12-12 answer "Leave paused, I'll handle it") |

## R4 progress

- 2026-12-14 W12 built: `just check` exit 0, 2427 passed (+14); islands core 66. Gate change =
  `client_auth` admits exactly `GET /llmux/me` for a live non-admin key; keyless → 403; every other
  `/llmux/*` path keeps the admin gate (e2e `me_refuses_keyless_and_dead_keys_and_opens_nothing_else`).
  A default key's view carries no account name or `@` (e2e). Deviations: trace rev 10.
- 2026-12-14 W12 review: trinity R1 grok APPROVE, fable APPROVE, gpt REJECT (last_served read a pool
  the key no longer walks); all MUST-FIX and SHOULD fixed (3 tests red first; gate 2430 passed);
  R2 unanimous APPROVE, no blockers. Trace rev 11.

## Next

- W12 PR (owner merges: widens what a non-admin key reads) → release → W13 in soma-work.
