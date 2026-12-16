import QtQuick
import QtTest
import "production" as App

Rectangle {
    id: panel
    width: 720
    height: 600
    color: "black"

    App.Usage {
        id: usage
        anchors.fill: parent
        snapshotMode: true
        uiState: ({
            lifecycle: "ready",
            usage: {
                accounts: [{id: "account-1", display_name: "Example", provider: "grok",
                            status: "ok", healthy: true, paused: false, gauges: [],
                            pool: "custom", pool_label: "Existing pool"}],
                keys: [{id: "k1", name: "First key"}]
            }
        })
    }

    TestCase {
        name: "AccountMenuColors"
        when: windowShown
        property var menu

        function initTestCase() {
            // Basic.MenuItem uses light for hover and midlight for press. These
            // can both be white even when the popup defines its own highlight.
            const host = panel.Window.window
            host.palette.light = "white"
            host.palette.midlight = "white"
            host.palette.highlight = "white"
            host.palette.windowText = "white"
            menu = findChild(usage, "account-menu")
            verify(!!menu)
        }

        function init() {
            const card = findChild(usage, "usage-account-0")
            verify(!!card)
            mouseClick(card, 8, 12, Qt.RightButton)
            tryCompare(menu, "opened", true)
        }

        function cleanup() {
            menu.dismiss()
            mouseMove(panel, 2, 2)
        }

        function item(popup, text) {
            for (let i = 0; i < popup.count; i++) {
                const row = popup.itemAt(i)
                if (row && row.text === text)
                    return row
            }
            fail("Missing menu item: " + text)
        }

        function luminance(color) {
            function linear(value) {
                return value <= 0.04045 ? value / 12.92 : Math.pow((value + 0.055) / 1.055, 2.4)
            }
            return 0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
        }

        function readable(popup, row) {
            // Composite translucent colors over the real popup instead of
            // sampling antialiased glyphs at font- and scale-dependent pixels.
            const background = Qt.tint(popup.background.color, row.background.color)
            const a = luminance(background)
            function checkInk(part, minimum) {
                verify(part.visible && part.width > 0 && part.height > 0, row.text)
                const ink = part.color
                const alpha = ink.a * part.opacity * row.opacity
                const b = luminance(Qt.tint(background, Qt.rgba(ink.r, ink.g, ink.b, alpha)))
                const ratio = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05)
                verify(ratio >= minimum, row.text + " contrast " + ratio.toFixed(2) + ":1")
            }
            checkInk(row.contentItem, 4.5)
            if (row.subMenu)
                checkInk(row.arrow, 3)
            if (row.checked)
                checkInk(row.indicator, 3)
        }

        function hover(popup, row) {
            mouseMove(row, row.width / 2, row.height / 2)
            tryCompare(row, "highlighted", true)
            readable(popup, row)
        }

        function test_mouse_data() {
            return ["Pause", "Pool", "Until next reset", "Remove…"].map(text => ({tag: text}))
        }

        function test_mouse(data) {
            const row = item(menu, data.tag)
            readable(menu, row)
            const idle = row.background.color.toString()
            hover(menu, row)
            verify(row.background.color.toString() !== idle, "missing hover feedback")
            if (!row.subMenu) {
                mousePress(row, row.width / 2, row.height / 2)
                tryCompare(row, "down", true)
                readable(menu, row)
                mouseRelease(panel, 2, 2)
            }
        }

        function test_keyboard_remove() {
            const remove = item(menu, "Remove…")
            const idle = remove.background.color.toString()
            for (let i = 0; i < menu.count && !remove.highlighted; ++i)
                keyClick(Qt.Key_Down)
            tryCompare(remove, "highlighted", true)
            readable(menu, remove)
            verify(remove.background.color.toString() !== idle, "missing keyboard feedback")
        }

        function test_keyboard_and_pool_entries() {
            const remove = item(menu, "Remove…")
            const reset = item(menu, "Until next reset")
            const pool = item(menu, "Pool")
            const pause = item(menu, "Pause")
            const idle = remove.background.color.toString()
            hover(menu, remove)
            for (const row of [reset, pool, pause]) {
                keyClick(Qt.Key_Up)
                tryCompare(row, "highlighted", true)
                readable(menu, row)
                compare(remove.background.color.toString(), idle, "only the keyboard selection is highlighted")
            }
            keyClick(Qt.Key_Down)
            keyClick(Qt.Key_Right)
            const submenu = pool.subMenu
            tryCompare(submenu, "opened", true)
            const global = item(submenu, "Global")
            const unavailable = item(submenu, "Existing pool")
            const key = item(submenu, "First key")
            tryCompare(global, "highlighted", true)
            readable(submenu, global)
            verify(!unavailable.enabled && unavailable.checked)
            readable(submenu, unavailable)
            keyClick(Qt.Key_Down)
            tryCompare(key, "highlighted", true)
            readable(submenu, key)
            hover(submenu, global)
            keyClick(Qt.Key_Left)
            tryCompare(submenu, "opened", false)
            keyClick(Qt.Key_Down)
            keyClick(Qt.Key_Right)
            tryCompare(reset.subMenu, "opened", true)
            readable(reset.subMenu, item(reset.subMenu, "First key"))
            keyClick(Qt.Key_Left)
            keyClick(Qt.Key_Down)
            tryCompare(remove, "highlighted", true)
            readable(menu, remove)
        }
    }
}
