pragma Singleton

import QtQuick

QtObject {
    readonly property color panel: "#000000"
    readonly property color surface: Qt.rgba(1, 1, 1, 0.065)
    readonly property color surfaceHover: Qt.rgba(1, 1, 1, 0.10)
    readonly property color surfaceRaised: Qt.rgba(1, 1, 1, 0.14)
    readonly property color field: Qt.rgba(1, 1, 1, 0.075)
    readonly property color popover: "#212123"
    readonly property color border: Qt.rgba(1, 1, 1, 0.12)
    readonly property color borderStrong: Qt.rgba(1, 1, 1, 0.25)

    readonly property color primaryText: Qt.rgba(1, 1, 1, 0.95)
    readonly property color secondaryText: Qt.rgba(1, 1, 1, 0.70)
    readonly property color tertiaryText: Qt.rgba(1, 1, 1, 0.48)
    readonly property color disabledText: Qt.rgba(1, 1, 1, 0.39)
    readonly property color focus: "#67b5ff"

    readonly property color blue: "#0a84ff"
    readonly property color green: "#62c474"
    readonly property color amber: "#ffb300"
    readonly property color red: "#ff5c59"
    readonly property color cyan: "#30d5c8"
    readonly property color greenTint: "#122e1c"
    readonly property color amberTint: "#342300"
    readonly property color redTint: "#391417"

    readonly property string fontFamily: Qt.fontFamilies().indexOf("Inter") >= 0
        ? "Inter" : Qt.application.font.family
    readonly property string monoFamily: "monospace"
    readonly property int titleSize: 15
    readonly property int statusDot: 6
    readonly property int spaceXs: 4
    readonly property int spaceSm: 8
    readonly property int spaceMd: 12
    readonly property int spaceLg: 16
    readonly property int pagePadding: 12
    readonly property int sectionSpacing: 14
    readonly property int cardPadding: 12
    readonly property int peerGap: 10
    readonly property int formColumnGap: 10
    readonly property int fieldLabelWidth: 88
    readonly property int menuRowHeight: 36
    readonly property int controlHeight: 26
    readonly property int controlPaddingX: 10
    readonly property int iconTextGap: 6
    readonly property int segmentInset: 2
    readonly property int segmentItemHeight: 22
    readonly property int chipPaddingX: 7
    readonly property int chipPaddingY: 3
    readonly property int headerHeight: 38
    readonly property int cardRadius: 11
    readonly property int controlRadius: 6
    readonly property int hoverDuration: 100
    readonly property int pressDuration: 70
    readonly property int slideDuration: 155

    // The shell owns the desktop preference and freezes motion in snapshots.
    function motion(item, duration) {
        const window = item.Window.window
        return window && window.reducedMotion === true ? 0 : duration
    }

    function providerAccent(provider) {
        switch (String(provider).toLowerCase()) {
        case "claude": return "#dc8565"
        case "gemini": return "#6597ff"
        case "api": return cyan
        default: return primaryText
        }
    }

    function quotaAccent(remaining, constraining, warningLevel) {
        if (constraining === true || warningLevel === "critical" || remaining <= 0.1)
            return red
        if (warningLevel === "warning" || remaining <= 0.35)
            return amber
        return green
    }
}
