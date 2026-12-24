---
title: "llmux TUI: seven screens"
type: spec
tags: [llmux, tui, dashboard, logs, settings]
---

# 34. TUI: seven screens

Status: implemented
Date: 2026-12-25
Replaces the layouts of [18](18-tui-accounts-columns.md), [19](19-tui-accounts-sort-detail.md) and the screens of [05](05-findings-dashboard-overhaul.md), [14](14-usage-calendar-stats.md), [15](15-perf-telemetry-config-editor.md). The themes of [32](32-tui-themes.md) stay.

## The request

The owner, 2026-12-24: improve the TUI. Research enough, then refactor the whole so that the many metrics it prints read best, are easy to use, logs are easy to check and settings easy to change. A rewrite is fine.

Accepted when: opening the dashboard shows on the first screen what is wrong now and how much quota is left, and following a log line and changing a setting both end without leaving it.

## What was wrong

Measured on a live daemon with 16 accounts at 200×50, before:

- The first screen held 372 numbers of much the same weight. What was wrong was a tag in the title line (`[WARN] …`).
- The numbers needed for "will the quota last" were there (percentage, reset time, burn) but the answer was not.
- Ten tabs opened by unrelated letters (`g` for stats, `U` for usage, `?` for misc), and the same letter meant different things on different tabs (`f`, `r`, `R`, `a`).
- The attached dashboard got the last 100 log lines, had no filter and no way from a line to its request. Attached to a daemon started without a terminal, which is how `llmux run` starts one, it showed none.
- The config tab named settings as the file does, without what they do, their default or what they take, and 18 of its rows only sent the reader to the file.

## Decisions

1. **One question per screen**, seven screens, digits `1`–`7`: Home, Accounts, Requests, Usage, Speed, Logs, Settings. The old letters still open what replaced their tab.
2. **Home gives answers, not figures.** The top row is what is wrong, in words, worst first. A provider's line says whether its quota lasts until the next reset. Figures that explain an answer are one key away.
3. **A list and what is selected in it.** Every list screen explains the selected row beside or under it. No pane is resized by hand.
4. **One filter language** for requests, logs and settings: words, `field:value`, `-term`.
5. **Everything has a name.** `:` runs a screen, an action or a setting by name. `?` and the bottom row read the same key table (`screens/help.rs`).
6. **Settings come from one table** (`src/settings.rs`): the daemon checks and stores with it, the screen draws from it. A test fails when a field of the config is in neither that table nor the list of what is only in the file.
7. **Colour has a meaning.** Provider names, orange for "will not last", red for "failed". Quiet text for labels. The rest is the terminal's own text colour.

## Interfaces added

| Interface | What it does |
|---|---|
| `GET /llmux/logs?after=N` | Log lines from number `N` on, structured (`seq`, `at_ms`, `level`, `target`, `message`, `fields`), with the daemon's `pid` so a reader notices a restart. Admin credential |
| `GET /llmux/settings` | Every setting: stored value, value in use, default, and the config file's path. Admin credential |
| `POST /llmux/settings/set` `{key, value}` | Checks and stores one setting; `null` puts the default back. Answers `{key, value, applied}`. Admin credential |

The daemon keeps 5,000 log lines, and 1,000 warnings and errors beyond them. `POST /llmux/settings` is unchanged for its other users.

An older daemon answers none of the three: the Settings screen then says that `llmux restart` is needed, and Logs reads the log file when the daemon is on the same machine.

## Where every figure went

| Before | Now |
|---|---|
| Title line: verdict, counts of 429 and 5xx | Top row, in words; `status:` filter on Requests |
| Title line: port, pid, uptime, version | Uptime and version top right; the rest under "This daemon" on Settings |
| Accounts table: status, 7d gauge, reset, Fable, tokens, plan, `rst` | Home (quota) and Accounts (everything) |
| Accounts table: in flight, errors, last use | Accounts: `now`, and the selected account's lines |
| Scheduler: current, next, mode | The arrow and `next request` on Home; mode is the setting "Choose accounts by" |
| Scheduler: last switch and its reason | A line in Requests, and in Logs |
| Scheduler: poll state, back-off | The selected account's `quota read` line; the top row when it is overdue |
| Totals: requests, errors, tokens in and out | "This daemon" on Settings |
| Models strip, `stats` tab | Usage by model; Home's six most expensive today |
| Tokens-per-day chart | Usage, measure `tokens`, by day |
| Per-account tokens over 24 h and 72 h | Usage by account |
| Activity feed, its folding and detail | Requests, with the failure's reason in the detail |
| Settings row (codex model, effort, fast, grok effort) | Home's provider lines (model, effort) and Settings |
| `usage` tab | Usage |
| `keys` tab, its windows and model filter | Usage by client key |
| `perf` tab: series table | Speed |
| `perf` tab: tokens-a-second chart | The trend beside each number on Speed |
| `perf` tab: health per provider and day | The provider rows and their trends on Speed |
| `sessions` tab | Requests by conversation (`g`, or `s` from Home) |
| `logs` tab | Logs |
| `config` tab | Settings |
| `misc` tab: keys, sizes, build | `?`, and "This daemon" on Settings |

Removed without a replacement, because the thing they worked around is gone: dragging pane borders, the `z` fold, the compact list (`V`), the confidence dimming of trend cells with few samples (Speed shows models with ten requests or more), the exact number of a past day on Speed.

## Code

`src/tui/mod.rs` keeps the event loop, the link to the daemon and the keys. `src/tui/ui.rs` draws the frame around a screen, its menus, questions and viewers. Each screen in `src/tui/screens/` owns its state, its keys and its drawing; `kit.rs` has what they share (columns that drop by rank, bars, charts, the cursor), `pace.rs` the forecast, `filter.rs` the filter, `feed.rs` the numbered list of requests from memory and file.

The forecast is a straight line from the start of the account's week: 40 % used in two days means that the rest is used in three. It says nothing for the first 5 % of the week. Paused accounts are left out of a provider's sum.

## Checked

- `cargo test`: screens drawn at 80×24, 120×35 and 200×50, both themes and without colour; no e-mail address survives anonymous mode on any screen; no key in any frame.
- By eye: every screen against a live daemon with 16 accounts and against a stand-in with invented people, at the same three sizes.
