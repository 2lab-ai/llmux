import QtQuick
import QtTest
import "../../qml" as Shell

Rectangle {
    id: panel
    // grabImage crops the window in physical pixels to the item's size.
    // Keep the full 96 × 48 DIP sample inside that crop on a scaled display.
    readonly property real ratio: Screen.devicePixelRatio
    width: Math.ceil(96 * ratio)
    height: Math.ceil(48 * ratio)
    color: "black"

    Item {
        y: 24
        width: 96
        height: 24
        clip: true
        // This off-viewport glyph must not paint over the header.
        Shell.IslandIcon { x: 4; y: -20; name: "privacy"; size: 16; color: "white" }
        Repeater {
            model: ["refresh", "folder", "key", "close"]
            delegate: Shell.IslandIcon {
                required property string modelData
                required property int index
                x: index * 24 + 5
                y: 5
                name: modelData
                size: 14
                color: "white"
            }
        }
    }

    TestCase {
        name: "IslandIcons"
        when: windowShown

        function test_scaled_icons_and_clip() {
            tryVerify(function() {
                const image = grabImage(panel)
                const cell = 24 * panel.ratio
                const marks = [0, 0, 0, 0]
                for (let y = 0; y < 2 * cell; ++y) {
                    for (let x = 0; x < 4 * cell; ++x) {
                        if (image.red(x, y) <= 64)
                            continue
                        if (y < cell)
                            return false
                        ++marks[Math.floor(x / cell)]
                    }
                }
                return marks.every(count => count > 5)
            }, 1500, "expected four visible icons and a clean header")
        }
    }
}
