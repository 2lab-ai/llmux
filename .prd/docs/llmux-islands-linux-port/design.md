# llmux Islands presentation contract

The Linux preview follows the shipped macOS workspace, Statistics and menu
hierarchy. Stable Linux v0.2.28 retains the earlier presentation. The SwiftUI
and Qt shells share Rust state, actions and privacy rules. Each renders its
own native controls.

## Linux geometry and motion

Dimensions are device-independent pixels. [Main.qml](../../../llmux-islands-linux/qml/Main.qml)
owns the window and [IslandMotion.qml](../../../llmux-islands-linux/qml/IslandMotion.qml)
owns the transition.

| Surface | Geometry |
| --- | --- |
| Closed | 38 high, at least 232 wide without a camera gap, top and bottom radii 6 and 14 |
| Usage and Statistics | 600 content width plus 31 on each side |
| Menu | 480 content width plus 31 on each side |
| Open panel | Header 38, bottom inset 14, shadow allowance 6, top and bottom radii 19 and 24 |
| Account tiles | Two equal columns with a 10 gap, one column below 470 content width |
| Controls | Default height 26, horizontal padding 10, radius 6, menu row height 36 |

Live pages narrow to fit the active screen and scroll when their content
exceeds the available height. Usage follows content height. Statistics
holds at 640 across tabs. The menu grows from 520 to 700 for connection,
events or diagnostics. Cap these last two surfaces at screen height minus
72 before the shadow. Fixture captures use the target widths and
page-specific heights. The toolbar and body share the same side insets.

- Keep the top center fixed. Grow the shoulders first on reveal and tuck
  the content upward on close. Reverse from the current shape.
- A full reveal targets 225 ms, a full close 175 ms and a page change 130 ms.
  Shorten interrupted transitions. Move the grid over 135 ms after attention
  triage. Routine dashboard polls leave the grid in place.
- Render intermediate shapes in Qt Quick. Publish final window metrics to
  Rust and keep the native input mask aligned with the visible panel.
- Use immediate transitions for fixture snapshots, a zero KDE animation
  duration or `LLMUX_ISLANDS_REDUCE_MOTION=1`.

## Interaction

Hover for 300 ms to open. Leaving starts a 500 ms timer only for hover-opened
panels. Reentry cancels it. Clicking inside pins the panel. Protect active
editors, menus and the folder picker. The header center or Esc closes the
panel. A completed close resets the next page to Usage.

The menu button and `Ctrl+,` toggle the menu and prior page. Usage and
Statistics are menu rows with `Ctrl+1` and `Ctrl+2` shortcuts.

- [Usage](../../../llmux-islands-linux/qml/Usage.qml) shows connection state,
  setup, local project controls, attention rows and account tiles. Retain
  minimized or dismissed issues by account and condition. A new issue stays
  above the grid. Keep the selected client and folder in memory only.
- [Gauges](../../../llmux-islands-linux/qml/UsageGauge.qml) show quota and
  time remaining as two ten-segment tracks. Offset Fable by three pixels
  and turn it red only when the daemon marks it constraining. Preserve
  unavailable readings. Display only projected names and safe plan labels.
- [Statistics](../../../llmux-islands-linux/qml/Statistics.qml) has Overview,
  Models, Clients and Health. Activity and operation details open in Overview.
- [Menu](../../../llmux-islands-linux/qml/Menu.qml) provides display controls,
  connection settings, updates, events, autostart and diagnostics.

## Verification

Run [the Linux gates](../../../llmux-islands-linux/README.md#verification)
and compare the seven open-panel views and four closed labels. Check focus,
pointer interaction, rapid reversals, reduced motion, long and masked names,
missing readings, connection failures and narrow screens. Verify terminal
requests with synthetic paths and a stand-in executable. Preserve the
[historical captures](visual-receipts/) with their original geometry.
