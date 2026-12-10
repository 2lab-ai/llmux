# account-lending — convergence loop

SSOT: ./ssot.md (frozen) · Spec: ../28-account-lending-and-key-pools.md ·
Evidence: ../research/key-account-binding-2026-12-10.md · Repo: 2lab-ai/llmux · Started: 2026-12-10

Status: R0 (research and plan) written; waiting for the owner's decisions D1–D6 in the spec. No code.

## Build facts (measured 2026-12-10)

- Code read at `origin/main` 334e9f7 (preview 2026-11-27-0748-334e9f74c91c), the build the shared-host
  daemon runs (`llmux status`, 2026-12-10 17:0x KST).
- The shared-host daemon runs `scheduler.mode = default`, save mode off, `routing.default_group = claude`.
- The team bot's soma-work runtime points at that daemon (`auth-runtime.json` mode `llmux`, base URL on
  the same host).
- Rust gate for later rounds: `just check` (fmt + clippy -D warnings + tests).

## R0 — plan (this round)

| ID | Work unit | Status | Gate / note |
|---|---|---|---|
| W0 | Stage 0 recipe tried on one lent Claude account on the shared host (operator run) | 🚪 | Owner go; needs an unassigned account. Observe: paused account shows 7d reading; after resume, activity shows it served |
| W1 | Stage 1: per-account `tier` + `lend_until` in config, `select.rs` tier partition, status fields | 🚪 | D1. Contract tests = spec scenarios 1–4, RED first |
| W2 | Stage 2: pools, policies, key→policy; lanes `(group, pool)` for `current` / `fable_current` / `manual_pin` | 🚪 | D2, D3, D6; human implementer + security review (#22) |
| W3 | Stage 3: `GET /llmux/me` per-key view | 🚪 | D4; #248 and #257 constraints |
| W4 | soma-work: `auth` card "my policy" section, admin policy column, key split per surface | 🚪 | D5; soma-work repo |
| W5 | Delete orphan `paused_accounts` names; make `remove_account` drop its pause and limit entries | 🔴 | Independent; found while researching (schema.rs:1433) |

## Next

- Owner answers D1–D6 → external review of 28 → freeze → W1.
