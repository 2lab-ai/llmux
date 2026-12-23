---
title: "llmux TUI themes — frozen request and scope"
type: spec
tags: [llmux, tui, themes, ssot]
---

# TUI themes — SSOT

Status: implemented 2026-12-23, see [32](../32-tui-themes.md). The text below is the frozen plan of 2026-10-23, kept as written.
Files it names that are not here (the two planning documents, the HTML preview, the verification record and the reference picture) stayed on the `docs/tui-theme-prd` branch. The planning documents 25 and 26 it names became 32; 25 and 26 in this folder are other documents.
Date: 2026-10-23
Frozen source revision: `f5974038045e7e42a662732c7d0d28a485e43dd9`

## Original user request — verbatim

```text
$using-dotprd 스킬 찾아서 그 스킬로 llmux 디폴트 화면 색상이나 ui 테마를 이걸로 해줘 
 
image file: /Users/zhugehyuk/.codex/attachments/989ce7b7-331c-4b03-8865-6849e57e63c7/image-1.png 

ui prd까지만 해줘 그리고 llmux 현재 색상 테마도 classic으로 해주고 이 이미지의 테마는 new 테마로 해서 해줘 config에서 변경할 수 있도록
```

## Interpretation and completion boundary

Referent = **the default llmux terminal dashboard (ratatui), local and remote**, not a browser dashboard or Islands redesign.
Acceptance = the user can compare classic/new in the standalone preview and read an implementable configuration/UI contract, while clearly seeing that nothing has been applied to a running product.
This work follows `using-dotprd`'s spec-freeze stage only. The explicit **PRD-only** request overrides product implementation, product convergence, push and deployment stages; the parent may make a local documentation-only checkpoint commit.
The PRD task can be finished without a user approval gate; implementation and its runtime acceptance remain **planned**, not shipped.

## Package and ownership

| Artifact | Role |
| --- | --- |
| `25-tui-themes.md`, now [32](../32-tui-themes.md) | Product/UI contract, corrected tokens, coverage and accessibility targets |
| `26-tui-theme-architecture.md`, now [32](../32-tui-themes.md) | Frozen-source evidence, full configuration round trip, file map and planned tests |
| `preview.html` | Standalone comparison; simulated synthetic data only |
| `assets/reference.png` | User screenshot as PRD evidence, not an asset to include in product builds |
| `verification.md` | PRD/browser verification receipts and explicit implementation-test boundary |

All deliverables live under the target checkout's `.prd/` root. Only this PRD package is included in the documentation checkpoint; product source, installed binaries, real configuration and services remain untouched.
Primary baseline is `/Users/zhugehyuk/2lab.ai/llmux` at the frozen revision. The isolated target is `.worktrees/docs-tui-theme-prd` on `docs/tui-theme-prd`; unrelated worktrees are neither a baseline nor an edit target.

## Frozen decisions — proposed, not shipped

1. Current appearance is named **classic**. It retains terminal defaults, ANSI named colors, modifiers, current RGB exceptions and configured gradients; it is not forced to a browser-style RGB palette.
2. Future default is **new**, selected by the top-level `tui_theme` field with exactly `classic` / `new`.
3. Missing config key on a new daemon resolves **new**. Missing theme field from an old daemon dashboard resolves **classic** and unsupported capability. These defaults must stay separate.
4. Extend the existing Config overlay and **POST `/llmux/settings`** path. Local uses shared `apply_settings`; remote queues the same request. Validate → atomic read-merge-write → live holder → dashboard → common renderer.
5. Live theme change requires no daemon restart. Invalid/auth/write-failure paths leave live theme unchanged. A manual JSON edit waits for the existing config load/restart path; no new file watcher.
6. Gate remote theme actions on advertised theme support. A 200 is insufficient: require typed ACK `ok`, `applied` containing `tui_theme`, no theme restart entry, and fresh post-ACK dashboard confirmation. Old-daemon unknown-field `applied:[]` is unsupported/UNVERIFIED.
7. Preserve the existing ACK's `email_anonymous` echo for Islands and `{}` semantic no-op. No config path keeps the existing 500-before-live behavior. Unknown transport/ACK outcomes are reconciled, not assumed rolled back.
8. Preserve OpenAI **frontend endpoint** rows `#282828` in both truecolor themes, including failures and folded/expanded rows. Backend/provider color is a different axis; selection must not erase endpoint origin.
9. Keep `tui_effects` and all `tui_gradient` defaults, strings, overrides and effects behavior unchanged in both themes. Do not migrate gradient values or introduce theme-dependent gradient types/defaults.
10. Keep dense layout, gauge semantics, keyboard/mouse actions, animation glyphs, accounts widths/sorting/detail behavior; cover every terminal surface, footer, charts, connecting/empty/error states and raw/input/account modals. Clear must be followed by surface repaint.
11. No branding, wallpaper, transparency, web product UI, real account data or credentials. The screenshot is a color/terminal-style reference only.
12. Docs now: **N/A — planned-only**. Future implementation owns `docs/configuration.md` and `docs/operational-reference.md`. Existing shipped 01/02 and public documentation are not edited to imply implementation.
13. NEW's color-capability/`NO_COLOR` transformations do not apply to classic: classic preserves the frozen baseline emission under the same terminal environment, including direct RGB exceptions and gradients.
14. Demo-mode daemons reject any settings request containing `tui_theme` before write/live mutation (400, read-only-in-demo error). A suppressed demo write must never produce a persisted-theme success claim.

## Reference identity and corrected visual target

- Source: the image path in the verbatim request; packaged as `assets/reference.png`.
- Verified dimensions: **3841 × 2161**.
- Verified SHA-256: `860dd29847cfd8fdb3ae20154ace9c53250da6105d0268ee7e729bc8e2279f12`.
- Reference colors: `#0d081a`, `#cb033b`, `#824097`, `#261336`; supplied sampled cyan `#14b4b1`, lime `#b4d25d`.
- Proposed tokens: `bg #0d081a`, `panel #140d25`, `raised #211431`, `border #8c6da6`, `borderMuted #3b2852`, `text #e8def5`, `muted #aa9cbd`, `cyan #20c9cf`, `magenta #ff5188`, `success #bdd85b`, `warning #efad67`, `error #ff6b8e`, `blue #7e9cfa`, `selection #30203f`.
- Corrected magenta and functional border are the accepted PRD palette, replacing the earlier draft colors. Saturated reference magenta is decorative only.
- Internal normal-text target ≥4.5:1; functional-edge target ≥3:1. Background order: `[bg, panel, raised, selection, #282828]`.
- Recalculated magenta ratios: `[6.36, 6.09, 5.61, 4.83, 4.76]`; border: `[4.55, 4.36, 4.01, 3.46, 3.41]`; other supplied text minimum ≥5.44. Decorative `borderMuted` excluded.
- These calculations do not certify a terminal or animation. Classic terminal palettes and user-authored gradient overrides are outside guarantees; built-in gradient frames must be sampled at implementation without silently replacing defaults.

## Evidence and verification labels

- **Observed source:** direct reads of frozen root-checkout files named in the architecture plan; `SettingsLive` lives in `src/proxy/server.rs:219`, not `src/state.rs`.
- **Observed artifact:** reference image inspected; source/copy hash and dimensions checked; corrected flat-color contrast recalculated.
- **Preserved contracts:** [08 animations](../08-tui-animations.md), [15 config editor](../15-perf-telemetry-config-editor.md), [18 columns](../18-tui-accounts-columns.md), [19 sorting/detail](../19-tui-accounts-sort-detail.md); linked, not duplicated.
- **Observed baseline only:** `just check`, 1789 passed / 1 ignored; see `verification.md`. This does not establish that theme code or its live round trip exists.
- **Planned, not executed:** theme implementation tests T01–T16, production/local/remote live switching, terminal color-depth screenshots and built-in gradient-frame validation.
- **Observed preview:** browser interaction, embedded-contract and artifact audits are recorded in `verification.md`; all settings interactions are simulations.
