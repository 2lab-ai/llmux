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

## R2 — closed 2026-12-11

- measured 1✅ 0🟡 0🔴 0🚪 4⚫ · result: two-engine spec review (GPT: FIX-FIRST, 2 must-fix; Opus vs code: FIX-FIRST, 7 must-fix + 4 should-fix) folded into spec 28 and trace rev 2, plus owner's UI requirements (ssot entry 5); W8–W11 superseded by the reviewer's compile-independent split (R3 W15–W20) · closed rows: W7, W8, W9, W10, W11

### Closed rows

| ID | Source | Universe Item | Observable Acceptance | AS-IS Evidence | Status | Gap | Dispatch | Verification Evidence | Last Measured |
|---|---|---|---|---|---|---|---|---|---|
| W7 | ssot 4 | External spec review, two engines | both verdicts and findings folded into the spec | spec 28 rev 1 | ✅ | — | gpt6-reviewer + senior-software-engineer (opus) | findings F1, F2 (GPT); 1–11 (Opus) → trace.md Trace Deviations rev 2 | 2026-12-11 |
| W8 | ssot 3 | Scheduler lanes | — | — | ⚫ | superseded by W15 + W16 | — | — | 2026-12-11 |
| W9 | ssot 3 | Forward walk | — | — | ⚫ | superseded by W17 | — | — | 2026-12-11 |
| W10 | ssot 3 | Config + endpoints + CLI + TUI column | — | — | ⚫ | superseded by W18 + W19 | — | — | 2026-12-11 |
| W11 | ssot 2 | End time | — | — | ⚫ | superseded by W20 | — | — | 2026-12-11 |

### Round section (as it was in loop.md)

R2 — spec review. Baseline gate on the feature worktree: `just check` exit 0, 2301 passed, 107 s
(2026-12-11 13:4x KST). Reviews: GPT engine F1 (shared position) and F2 (reset end time drifts);
Opus checked against the code: lane walk outcomes (#71/#83), header-less 429 must fall through,
pool state live + applied at boot, per-pool mode carrier, `Lane.group` stays optional, served lane
through the request, display order per lane; should-fix: `LendEnded` hard failure, manual switch
lane, walk-scoped group check, config edge cases. Main thread re-read forward.rs:1875-1922,
3203-3206, server.rs:226-232, 448-452, 1176-1180, select.rs:1180-1193 before accepting.

## R3 — closed 2026-12-14

- measured 8✅ 0🟡 0🔴 0🚪 0⚫ · result: first build shipped — merged 2lab-ai/llmux#347 (`67b023bd6117`), preview `preview-2026-12-11-1344-67b023bd6117`; owner's local daemon and the shared-host daemon run it (shared host restarted at idle 2026-12-11 15:53Z; the two subscriptions from the worked example lent to key Z until 12/18 22:00) · closed rows: W15–W22 · PR #347

### Closed rows

| ID | Source | Universe Item | Observable Acceptance | AS-IS Evidence | Status | Gap | Dispatch | Verification Evidence | Last Measured |
|---|---|---|---|---|---|---|---|---|---|
| W15 | ssot 3+5 | Lane plumbing, no behaviour change: `Lane{Option<BackendGroup>, PoolId}`, `pool` on account state/snapshot (always `shared`), lane-keyed slots, `in_lane`, lane-filtered `soonest_reset`, `lane_mode`, lane on `AccountLease` | spec 28 scenarios | — | ✅ | — | opus-coder (one unit per agent) | see round section: commit + gate per unit | 2026-12-11 |
| W16 | ssot 3+5 | Membership + live state: `apply_pools`, `PoolRouting` Arc, boot + `apply_roster` apply, `eval_lanes` at all sites, key lifecycle | spec 28 scenarios | — | ✅ | — | opus-coder (one unit per agent) | see round section: commit + gate per unit | 2026-12-11 |
| W17 | ssot 3+5 | Forward walk: two passes, combined outcome, served lane through the request, walk-scoped group check, `pool` on activity | spec 28 scenarios | — | ✅ | — | opus-coder (one unit per agent) | see round section: commit + gate per unit | 2026-12-11 |
| W18 | ssot 3+5 | Read surfaces: status/dashboard fields, `view.rs` rebuild, per-lane order, TUI `pool` column, `llmux status` | spec 28 scenarios | — | ✅ | — | opus-coder (one unit per agent) | see round section: commit + gate per unit | 2026-12-11 |
| W19 | ssot 3+5 | Operator writes: endpoints, validation, normalization, CLI `pool` / `key pools`, `remove_account` cleanup, docs | spec 28 scenarios | — | ✅ | — | opus-coder (one unit per agent) | see round section: commit + gate per unit | 2026-12-11 |
| W20 | ssot 3+5 | End time: `reset` resolved once and stored, `LendEnded` hard failure, tick expiry | spec 28 scenarios | — | ✅ | — | opus-coder (one unit per agent) | see round section: commit + gate per unit | 2026-12-11 |
| W21 | ssot 3+5 | TUI switcher picker (`d`, `Enter`, `u`) | spec 28 scenarios | — | ✅ | — | opus-coder (one unit per agent) | see round section: commit + gate per unit | 2026-12-11 |
| W22 | ssot 3+5 | Islands: core `AssignPool` op + macOS bridge + Swift menu + Linux menu | spec 28 scenarios | — | ✅ | — | opus-coder (one unit per agent) | see round section: commit + gate per unit | 2026-12-11 |

### Round section (as it was in loop.md)

## R3 — build

Order: W15 → W16 → {W17, W18, W19} → W20 → W21; W22 can start after W19's contract is fixed.

| ID | Work unit | Status | Gate / note |
|---|---|---|---|
| W15 | Lane plumbing, no behaviour change: `Lane{Option<BackendGroup>, PoolId}`, `pool` on account state/snapshot (always `shared`), lane-keyed slots, `in_lane`, lane-filtered `soonest_reset`, `lane_mode`, lane on `AccountLease` | 🟡 | done, see R3 progress; row moves at R3 close |
| W16 | Membership + live state: `apply_pools`, `PoolRouting` Arc, boot + `apply_roster` apply, `eval_lanes` at all sites, key lifecycle | 🟡 | done, see R3 progress; row moves at R3 close |
| W17 | Forward walk: two passes, combined outcome, served lane through the request, walk-scoped group check, `pool` on activity | 🟡 | done, see R3 progress; row moves at R3 close |
| W18 | Read surfaces: status/dashboard fields, `view.rs` rebuild, per-lane order, TUI `pool` column, `llmux status` | 🟡 | done, see R3 progress; row moves at R3 close |
| W19 | Operator writes: endpoints, validation, normalization, CLI `pool` / `key pools`, `remove_account` cleanup, docs | 🟡 | done, see R3 progress; row moves at R3 close |
| W20 | End time: `reset` resolved once and stored, `LendEnded` hard failure, tick expiry | 🔴 | depends-on W19; scenario 6 |
| W21 | TUI switcher picker (`d`, `Enter`, `u`) | 🟡 | done, see R3 progress; row moves at R3 close |
| W22 | Islands: core `AssignPool` op + macOS bridge + Swift menu + Linux menu | 🟡 | done, see R3 progress; row moves at R3 close |
| W12 | Per-key view `GET /llmux/me` | 🚪 | Later phase; #248 allowlist + security review; separate PR |
| W13 | soma-work: "my pools" on the `auth` card, admin pool column, separate bot and personal keys | 🚪 | soma-work repo; after this ships |
| W14 | Delete orphan `paused_accounts` names on both daemons | 🔴 | Operator step after W19 ships |
| W23 | Worked example on the team's daemon: two subscriptions resetting ~10 h → `key:Z` | 🚪 | Needs the build on that daemon; restarting it is the owner's call |

## R3 progress (rows move to loop.done.md when R3 closes)

- 2026-12-11 W15 done: commit 21f0e1a; `just check` exit 0, 2311 passed (2301 + 10), 175 s; islands-core `cargo check --all-targets` exit 0. Existing tests changed only mechanically (pool field, slot keys). Not yet in W15: callers still use the unfiltered `soonest_reset` and `selection_order`; W17/W18 switch them.

- 2026-12-11 W16 done: commit 2e1daba; `just check` exit 0, 2323 passed (+12), 43 s (warm); islands-core check exit 0.
  Deviation: `apply_pools` takes live key ids (trace T2 3c shows two args). Interim: a subscription
  moved out of `shared` serves nothing until W17. Carried to later units:
  - W18: `PoolSnapshot::is_current` counts pool-lane currents (readers dashboard.rs:1775, 2074;
    server.rs:3001; tui/mod.rs:5653; select.rs:998; tui/ui.rs:4382, 6626, 6811, 8955); TUI `R`
    reload (tui/mod.rs:5617) does not re-apply pools; non-shared lane switches only log.
  - W19: `LLMUX_DEMO_MODE` aliases names but not `account_pools` keys; docs for the four new maps.
  - Known race (same as pause/limits today): `apply_roster` from a config read before a concurrent
    key revoke can treat that key as live until the next apply.

- 2026-12-11 W17 done: commit 2a030c6; `just check` exit 0, 2337 passed (+14), 276 s; islands-core check
  exit 0. Scenarios 2, 3 (ceiling and long retry-after), 3b, 4, 7, pass 2 and the cross-lane sweep were
  red first; every existing #71/#83 test passes unchanged. Deviations recorded in trace.md (rev 3).
  Carried: W18 shows `pool` on the in-flight row; docs for `pool` in activity.jsonl/raw-io go with W19.
  `lease_in`/`pick_in` still use the unfiltered `soonest_reset` internally (forward.rs recomputes per lane).

- 2026-12-11 W19 done: commit 3b79eda; `just check` exit 0, 2359 passed (+22), 45 s; islands-core check exit 0;
  `llmux pool --help` lists assign/new/rm/default/list. Built API (Islands and TUI call these):
  `POST /llmux/pools/assign {account, pool, until?}` → `{ok, entry}`; `/llmux/pools {name, mode?}`;
  `/llmux/pools/remove {name}`; `/llmux/pools/default {pools}`; `/llmux/keys/pools {id, pools|null}`;
  refused → 400 `{error:{message}}`. `GET /llmux/status`: `pool` per account, `pools[]`, `default_pools`.
  `GET /llmux/keys`: `pools` per key. Carried: W18 builds `pool_label`, `pool_until`, `current_by_lane`
  and the dashboard doc `pool`; W20 resolves `until_source: reset` only from a reading with
  `resets_at > now` and updates the "not enforced yet" sentences in schedulers.md and
  operational-reference.md. Deviations in trace.md rev 4.

- 2026-12-11 W18 done: commit dd6718b; `just check` exit 0, 2377 passed (+18), 237 s; islands-core tests
  54 passed. Status/doc fields: per account `pool`, `pool_label`, `pool_until`; top level
  `current_by_lane`, `pools[]`. TUI: `pool` column (global / key name / pool, `· until HH:MM`),
  detail line and modal row; a lane current shows active. No-pools account order is identical to
  334e9f7 (fixed after a first pass changed it; test pins it). Carried: non-shared lane switches
  only log (no feed row); the eval tick reads the routing flag from boot config (existing).

- 2026-12-11 W20 done: commit 189407a; `just check` exit 0, 2391 passed (+14), 771 s (machine shared with
  the Islands build and another session's tests; TIME_WAIT 58). Scenario 6, restart-after-reset,
  pending reset (expired vs future reading) and failed-write retry were red first. Added after the
  first pass: one process-wide config-write lock over every in-process writer (17 sites) with a
  racing test (red first); NoConfigDir warns once per account. Main thread checked the locked
  sections for re-entry: none takes the lock again.

- 2026-12-11 W22 done: commit e39b39b (merged 36887d7). Islands core 66 passed (+12), macOS bridge 14
  (+1), Linux `--no-default-features` 98 (+1), macOS app `xcodebuild test` 166 (+10), build succeeded;
  snapshot `usage-pool.png` (main thread looked: a tile reads `Z · until 05:16`, another `lent`, the
  refusal line under the tiles). Not verified locally: KDE menus (no Qt6 here; CI Arch job), the
  context menu itself (snapshot mode cannot draw it) — both go to the live receipt round. C ABI smoke
  links only without `-fatal_warnings` (local Homebrew rustc builtins target macOS 26.0; CI toolchain
  differs).

- 2026-12-11 W21 done: commit 6e664b3; `just check` exit 0, 2398 passed (+7); release build 115 s.
  `d` in the switcher and `Pool…` in the right-click account menu open the picker (Global, live keys,
  named pools); local end-to-end test moves a row from `global` to `Z`. Islands debug build shares the
  installed app's bundle id (`ai.2lab.LlmuxIslands`, installed app running) — its live right-click
  check waits for the preview install instead of a side-by-side debug run.

- 2026-12-11 live receipt (scratch daemon on :39456 from the branch's release binary, fake apikey
  subscriptions shared-a / spare-1 / spare-2, recording mock upstream on :39457; user daemon :3456
  untouched, scratch stopped by recorded pids):
  - scenario 1: all three new subscriptions `pool: shared`, label `global`.
  - `llmux pool assign spare-1 key:Z`, `spare-2 key:Z --until reset` → `pool list` shows both under Z.
  - scenarios 2 + 5: Z,J alternating ×3 → upstream served `spare-1, shared-a` ×3; `current_by_lane`
    `claude/key:…: spare-1`, `claude/shared: shared-a`.
  - fallback/recovery: both Z members paused → Z served by `shared-a`; resumed → `spare-1`.
  - scenario 11: TUI 200x45 first dashboard shows `pool` column (`global`, `Z`, `Z`) with `►` on each
    lane's current; `a` → `s` → row → `d` opens `pool · spare-2` (Global, J, Z (current)); `k` Enter →
    row reads `J`, status line `✓ ok moved spare-2 to J`, status API and config file agree.
  - Fixed from it: `pool list` called a pool without its own mode "global" → `mode: follows scheduler`
    (commit 75ead54). Final gate on 75ead54: `just check` 2399 passed; islands-core 66, macOS bridge 14.
  - Captures kept privately (owner notes); not in this public repo.

- 2026-12-11 merge gate: trinity (grok-4.7, gpt-6-astra, fable) unanimous APPROVE in round 1, no
  blockers; every SHOULD fixed in commit 38fd530 (lane membership at lease/commit, pass two avoids
  swept accounts, honest combined 429 wait, no-op loan tick writes nothing, key pools can set a mode).
  Final gate 2413 passed. PR #347 CI 8/8 green (incl. Arch KDE build of the Linux menus and the macOS
  app job) → merged → preview → owner's local daemon (one-shot upgrade + restart, polled) → shared host
  (launchd kickstart at in_flight 0).
- 2026-12-11 shared-host restart side effect: five Claude subscriptions came up paused because their
  names were already in `paused_accounts` from old removals while the old daemon had them live and
  unpaused (the old `remove_account` left pause entries behind; the old TUI `R` reload re-added
  accounts without re-applying pauses — both fixed in #347). The owner chose to handle it by hand;
  by 2026-12-14 the shared pool serves again.

## R4 — closed 2026-12-14

- measured 2✅ 0🟡 0🔴 1🚪 0⚫ · result: a key holder sees its own pools — llmux#353 merged (`a0a47e3571c2`), preview `preview-2026-12-14-0745-a0a47e3571c2`, owner's local daemon on it (`llmux me` live; keyless 403; `no-store` on control-plane answers; a default key's view on a scratch daemon carried no `@` and no account name); soma-work#1659 merged (`b7d0014a99db`), not deployed (deploy.yml runs on deploy/dev|prod). Shared host: the owner chose "Neither for now" for its llmux restart and soma-work deploy · closed rows: W12, W13, W14 · PRs #353, soma-work#1659

### Closed rows

| ID | Source | Universe Item | Observable Acceptance | AS-IS Evidence | Status | Gap | Dispatch | Verification Evidence | Last Measured |
|---|---|---|---|---|---|---|---|---|---|
| W12 | ssot 1 | `GET /llmux/me` + `llmux me` | a key holder reads its own pools, masked | trace T4 | ✅ | — | opus-coder | trinity R2 unanimous; review-of-legends findings fixed; CI 8/8; live on the owner's daemon + scratch | 2026-12-14 |
| W13 | ssot 1 | soma-work "내 구독 풀" | the auth card (own DM only) and key DM show the view | trace T5 | ✅ | — | opus-coder | GPT + Opus APPROVE; CI 5/5; merged | 2026-12-14 |
| W14 | research | stale `paused_accounts` names | — | — | 🚪 | owner handles by hand (2026-12-12) | owner | — | 2026-12-14 |

### Round section (as it was in loop.md)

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
- 2026-12-14 W12 PR 2lab-ai/llmux#353 open, CI 8/8 green; left for the owner to merge.
- 2026-12-14 W13 merged: 2lab-ai/soma-work#1659 (`b7d0014a99db`). Review GPT + Opus APPROVE, no
  blockers; SHOULDs fixed (null pool label, ephemeral pin, DM cap, 2 s timeout). CI 5/5 green
  (quality-gates full suite, lean-verify, sanitize, two required reviews). Merging does not deploy;
  until a daemon runs #353 the card shows the "not supported" line. Trace rev 12.

- 2026-12-14 #353 review-of-legends (required check) found P1s — the CLI followed redirects with
  `x-api-key`; control-plane answers lacked `no-store`; the TUI reload read the config before taking
  the write lock — plus P2/P3s. All fixed or refuted in commits e955521 and 9100f2c (gate 2446 passed);
  the owner asked for the merge ("You merge it").
