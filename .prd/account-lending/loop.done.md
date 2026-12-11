# account-lending — done (append-only)

Loop: ./loop.md · Each round close appends one block at the bottom; nothing above it ever changes. Rows here are snapshots (Last Measured frozen at move time).

## R0 — closed 2026-12-11

- measured 0✅ 0🟡 0🔴 0🚪 6⚫ · result: research plan written and answered; the owner replaced its design with the explicit-pool model (ssot.md entry 3), so every R0 work unit is superseded · closed rows: W0–W5 (R0) · commit: 0436fd2

### Closed rows

| ID | Source | Universe Item | Observable Acceptance | AS-IS Evidence | Status | Gap | Dispatch | Verification Evidence | Last Measured |
|---|---|---|---|---|---|---|---|---|---|
| W0 | ssot 2 | Stage 0 no-code lending recipe | paused account shows a 7d reading; after resume it serves | usage.rs:616-623 | ⚫ | superseded: recipe kept in the 28 "Today" section | — | local daemon: a paused account shows 47% used, resetting in 109 h (2026-12-11) | 2026-12-11 |
| W1 | ssot 2 | per-account `tier` + `lend_until` | lent account serves first | — | ⚫ | superseded: tier replaced by pool order (R1 W8–W11) | — | — | 2026-12-11 |
| W2 | ssot 1 | pools + policies + key→policy | dedicated per key | — | ⚫ | superseded: policy dropped, key holds a pool order (R1 W8–W10) | — | — | 2026-12-11 |
| W3 | ssot 1 | `GET /llmux/me` | key sees its own view | — | ⚫ | carried as R1 W12 | — | — | 2026-12-11 |
| W4 | ssot 1 | soma-work surfaces | "my policy" on the auth card | — | ⚫ | carried as R1 W13 | — | — | 2026-12-11 |
| W5 | research | orphan pause/limit entries | `remove_account` drops them | schema.rs:1433 | ⚫ | carried as R1 W10 (code) + W14 (operator cleanup) | — | — | 2026-12-11 |

### Round section (as it was in loop.md)

R0 — plan. Research (identity trace, scheduler state, control plane, soma-work keys, gateway prior
art, live topology) → spec 28 v1: account / pool / policy / key, staged 0–3, open decisions D1–D6.
Owner answers 2026-12-11: strict lent-first; explicit pools, each key orders its pools, `shared` is
the default and the fallback, one scheduler per pool; keys are neutral about who holds them.

## R1 — closed 2026-12-11

- measured 1✅ 0🟡 0🔴 0🚪 0⚫ · result: spec 28 rewritten on the owner's explicit-pool model, traces written, readings R1–R7 confirmed · closed rows: W6 · commits: 15631ea, 99e567f

### Closed rows

| ID | Source | Universe Item | Observable Acceptance | AS-IS Evidence | Status | Gap | Dispatch | Verification Evidence | Last Measured |
|---|---|---|---|---|---|---|---|---|---|
| W6 | ssot 3 | Owner confirms readings R1–R7 | owner answers the confirm question | report page (local server) | ✅ | — | main thread | ssot entry 4: "All seven as written (Recommended)" | 2026-12-11 |

### Round section (as it was in loop.md)

R1 — plan on the owner's model. Spec 28 rewritten (subscription / pool / key; readings R1–R7),
trace.md (T1 request, T2 operator, T3 end time), human-readable confirm page served from the local
report server (sha256 995faaaa…; Artifact refused because the session uses a gateway credential).
A fresh reader of the first screen flagged six ambiguous labels; fixed before serving. Owner
confirmed all seven readings.
