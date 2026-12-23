---
title: "llmux TUI themes: classic and new"
type: spec
tags: [llmux, tui, themes, configuration]
---

# 32. TUI themes: `classic` and `new`

Status: implemented
Date: 2026-12-23
Planned: 2026-10-23, as `25-tui-themes.md` and `26-tui-theme-architecture.md` on the `docs/tui-theme-prd` branch, against `f5974038`. This file replaces both.
Owner's words and frozen decisions: [tui-themes/ssot.md](tui-themes/ssot.md).
How the plan looked: [new](tui-themes/assets/preview-new.png), [classic](tui-themes/assets/preview-classic.png). Both are browser mock-ups with made-up data.

## What it does

The terminal dashboard draws in one of two themes, chosen by the config key `tui_theme`.

- `classic` is the dashboard as it was: the terminal's own palette, reverse video for the selection. Not one cell changed.
- `new` is dark violet with pink, cyan and lime accents, from the owner's reference picture. It is what a config that names no theme gets.

The theme belongs to the daemon. An attached dashboard draws the daemon's theme and ignores its own config. Layout, text, keys, click targets, animations, `tui_effects` and `tui_gradient` are the same in both.

## Config and compatibility

| Case | Result |
|---|---|
| Key absent, also in every config from before this change | `new`. The key stays absent through every later config write. |
| `"classic"` or `"new"` | That theme. |
| Any other value, wrong case, empty, `null`, a number | The load fails and the message names `tui_theme` and the two values. |
| The file edited by hand while the daemon runs | Takes effect at the next daemon start, like the other live settings. |
| New client, dashboard document without the field (an older daemon) | `classic`. The Config row is read-only: `daemon has no theme support`. |
| New client, a theme name it does not know | The document is refused like any malformed one: the last good frame and the reconnect banner stay. |
| Older client, newer daemon | It ignores the field and draws as it always did. |

The two defaults are separate on purpose. An absent config key is a daemon's own default. An absent document field means the daemon never chose a theme, and recolouring it would be wrong.

## Setting it

1. Config tab, `display` section, row `theme`. Enter or a click on the value switches to the other theme. No confirm step.
2. Local dashboards call `apply_settings`; attached ones send `POST /llmux/settings` `{"tui_theme":"classic"}` with the admin key.
3. The daemon checks the whole request, writes the config, switches the live value and answers `applied: ["tui_theme"]`. It is never under `restart_required`. The `email_anonymous` echo that Islands needs is unchanged.
4. The next dashboard document carries the theme and the colours change then. The client recolours nothing by itself.

| Refused | Answer | Effect |
|---|---|---|
| Unknown name, alone or with valid settings | 400, `tui_theme: unknown value …` | nothing written, nothing changed |
| `null` | 4xx from the request parser | same |
| Any theme while `LLMUX_DEMO_MODE` is on | 400, `tui_theme: read-only in demo mode` | same. Demo mode drops config writes, so a "saved" theme would be untrue. Other settings still work. |
| No config path, or the write fails | 500 | same |

An attached footer now shows the daemon's message for a refused setting, not only the status code.

The web console has the same control under 화면 표시: 터미널 색상 테마, 새 테마 or 기존 ([parity](webui-console/parity.md)).

## Colours

| Token | RGB | xterm | Where |
|---|---|---|---|
| `bg` | `#0d081a` | 232 | the frame, header, footer |
| `panel` | `#140d25` | 233 | the body of a tab over the dashboard |
| `raised` | `#211431` | 234 | modals, cards, menus, toasts |
| `selection` | `#30203f` | 236 | the selected row or item, in bold, with its marker |
| `border` | `#8c6da6` | 103 | rules, frames, dividers |
| `text` | `#e8def5` | 189 | text and values |
| `muted` | `#aa9cbd` | 146 | labels, hints, times, everything classic draws grey or dim |
| `cyan` | `#20c9cf` | 44 | focus and actions, codex |
| `magenta` | `#ff5188` | 204 | the open tab, claude |
| `success` | `#bdd85b` | 149 | healthy, a gauge with room, openrouter |
| `warning` | `#efad67` | 215 | warnings, a gauge filling up, grok |
| `error` | `#ff6b8e` | 210 | failures, a gauge past its limit |
| `blue` | `#7e9cfa` | 111 | running, gemini |

Every text colour is at least 4.5:1 and `border` at least 3:1 on every background it can meet, in both columns. `theme.rs` tests the table. The lowest are magenta at 4.76:1 on an OpenAI row in true colour and 4.55:1 on the selection in 256 colours.

- True colour is used when `COLORTERM` is `truecolor` or `24bit`; otherwise the xterm column. The indices are picked by hand. The nearest match would put the selection and an OpenAI row on one grey, magenta and error on one pink, and the border at 2.9:1.
- With `NO_COLOR` set, both themes draw the colourless frame llmux already had.
- Rows from the OpenAI endpoint keep `#282828` and rows from the Google endpoint `#1c2434`, over any surface and under any selection. In 256 colours they are 235 and 17.
- The model-name gradients keep their configured colours. In 256 colours `new` maps them to the nearest index.

## How it is built

The drawing code still knows one palette, the named colours in `ui.rs`'s `mod palette`. That is `classic`. For `new`, `theme::paint` (`src/tui/theme.rs`) is the last step of `ui::draw` and rewrites the finished frame:

```text
config tui_theme → SettingsLive.tui_theme_new → DocMeta → DashboardDoc.tui_theme (Option)
→ DashboardView.tui_theme → theme() → ui::draw → theme::paint(buffer, hits, colour level)
```

- A named colour becomes its token. The default background becomes the surface the cell lies on, read from the frame's own click map and modal layouts. DIM becomes `muted`, and a line glyph without a hue of its own becomes `border`.
- A reversed stretch becomes the selection. One reversed glyph alone is a caret and becomes a solid block. The open tab becomes a magenta block.
- A gauge's fill is also reverse video, and on the selected row it is the same cell as a reversed word. So under `new` the accounts table draws the fill as a background before the pass, and a bar stays a bar.
- An RGB cell passes through.

One pass covers every surface, including ones added later. A palette lookup in each drawing function would have touched about 150 places and left every `Clear` and every library widget to be handled one by one.

## Where this differs from the plan

- No `Palette` type passed through the drawing code (planned): the pass replaced it.
- No fetch generation and no `confirming` state: the typed acknowledgment and the next document are enough (owner's brief, 2026-12-23).
- No 16-colour table: without true colour the 256-colour table is used.
- `borderMuted` was dropped. Nothing draws a decorative separator apart from a border.
- The 5h column in the mock-ups is gone from llmux (2026-11-10).
- The connecting screen of an attached dashboard draws classic, as planned: before the first document there is no theme to follow.
- `xhigh` and `error`, and gemini and running, share one token each. Classic tells them apart by the light and dark forms of one ANSI hue; the words beside them do it here.

## Known limits

- The xterm palette has no dark violet, so in 256 colours the surfaces are near-black greys. The accents keep their hue.
- The built-in model-name gradients fall under 4.5:1 for part of each cycle: on `bg` the claude one at half of its phases (lowest 2.3:1), the codex one at a third (lowest 2.9:1). The library dims each letter to 45 % and back, and classic on a dark terminal does the same. The `max` rainbow stays above 5:1. The plan asked to report this rather than change the gradients. `tui_effects: false` gives plain bold names.
- Over SSH `COLORTERM` is usually not passed on, so a remote shell gets the 256-colour table until it is set there.
