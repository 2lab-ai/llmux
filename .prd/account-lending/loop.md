# account-lending — convergence loop

SSOT: ./ssot.md (frozen; entries 1–5) · Spec: ../28-account-lending-and-key-pools.md ·
Traces: ./trace.md (rev 2) · Evidence: ../research/key-account-binding-2026-12-10.md ·
Repo: 2lab-ai/llmux · Branch: feat/key-pools · Started: 2026-12-10

Status: R3 — build. R0–R2 closed, see loop.done.md.

## Build facts (measured)

- Gate: `just check` (fmt + clippy -D warnings + tests). Baseline on this branch before code:
  exit 0, 2301 passed, 107 s (2026-12-11).
- Code base: `origin/main` 334e9f7 (preview 2026-11-27-0748-334e9f74c91c), the build both daemons run.
- Islands gates: macOS = the Xcode project in llmux-islands (project.yml); Linux = cargo in
  llmux-islands-linux; shared core = cargo in llmux-islands-core. Measure each before its unit.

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

## Next

- trinity merge-gate review (3 engines) → push branch, PR, CI → merge → preview → local daemon.
