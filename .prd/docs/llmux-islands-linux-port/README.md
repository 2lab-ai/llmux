# llmux Islands for Linux

The [presentation contract](design.md) describes the Linux preview. Linux
stable v0.2.28 retains the original KDE layout. For installation, interaction
and verification, see the [Linux guide](../../../llmux-islands-linux/README.md).

## Architecture

The [Rust core](../../../llmux-islands-core/) owns the daemon client, reducer,
actions, effects, privacy and activity projection. Both apps consume the
[UI schema](../../../llmux-islands-core/contract/ui-contract.schema.json).

- macOS uses SwiftUI and AppKit through the existing C ABI.
- Linux uses Qt Quick, Kirigami and CXX-Qt. The shell owns placement, motion,
  desktop integration, display preferences and the local project launcher.
  Plasma Wayland uses LayerShellQt. X11 uses a top-centered tool window.

## Reference material

- [Design](design.md) covers the current dimensions, motion and behavior.
- [Inventory](inventory.md) and [platform mapping](platform-mapping.md) document
  the original port and platform choices.
- [Specification](spec.md) and [traces](trace.md) record the initial semantic
  contract and verification plan.
- [Visual receipts](visual-receipts/) preserve the earlier renderer’s images,
  source revisions and checksums. Use the current snapshot tests for preview.
