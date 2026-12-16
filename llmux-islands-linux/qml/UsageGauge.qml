pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls

// The 7d reading and its own reset share a row. Fable has a separate
// deadline, so its countdown belongs in the hover text rather than the clock.
Item {
    id: gauge

    required property var weekly
    required property var fable
    required property var tokenExpiry
    required property double clockMs
    property bool showTokenExpiry: false
    property bool muted: false
    property bool reducedMotion: false

    readonly property int segmentCount: 10
    readonly property int segmentSpacing: 1
    readonly property int rowOffset: showTokenExpiry ? 28 : 0
    readonly property int labelWidth: width < 225 ? 23 : 38
    readonly property int gutter: width < 225 ? 8 : 12
    readonly property int trackWidth: Math.max(1, Math.floor((width - labelWidth - gutter) / 2))
    readonly property real quota: remaining(weekly)
    readonly property real fableQuota: remaining(fable)
    readonly property int peek: fableQuota >= 0 ? 3 : 0
    readonly property real resetSeconds: secondsLeft(weekly.resets_at)
    readonly property real expirySeconds: secondsLeft(tokenExpiry.expires_at_ms)
    readonly property color quotaTint: muted ? "#c5ad83" : quota < 0 ? "#777777"
                                          : Qt.hsva(0.33 * quota, 0.85, 0.95, 1)
    readonly property color fableTint: muted ? "#a59071"
                                         : fable.constraining === true ? "#ff4d4d" : "#c7a3ff"
    readonly property string quotaText: percent(quota)
    readonly property string fableText: fableQuota >= 0 ? "(" + percent(fableQuota) + ")" : ""
    implicitHeight: rowOffset + 38 + peek
    Accessible.role: Accessible.StaticText
    Accessible.name: description()
    ToolTip.visible: hover.hovered
    ToolTip.delay: 350
    ToolTip.text: description()
    HoverHandler { id: hover }

    function remaining(reading) {
        const value = reading.remaining_fraction
        return reading.available === true && typeof value === "number" && isFinite(value)
                ? Math.max(0, Math.min(1, value)) : -1
    }

    function secondsLeft(timestamp) {
        return typeof timestamp === "number" && isFinite(timestamp) && timestamp > 0
                ? Math.max(0, Math.floor((timestamp - clockMs) / 1000)) : -1
    }

    function percent(fraction) {
        return fraction < 0 ? "--" : Math.round(fraction * 100) + "%"
    }

    function countdown(seconds) {
        if (seconds < 0)
            return []
        function part(number, unit, size, color) {
            return { "digits": String(number), "suffix": unit, "size": size, "tint": color }
        }
        function pair(number) { return String(number).padStart(2, "0") }
        const days = Math.floor(seconds / 86400)
        const hours = Math.floor(seconds / 3600) % 24
        const minutes = Math.floor(seconds / 60) % 60
        const day = "#f3aa08", hour = "#5984dd", minute = "#159090"
        if (days > 0)
            return [part(days, "d", 17, day), part(hours, "h", 14, hour), part(minutes, "m", 13, minute)]
        if (hours > 0)
            return [part(hours, "h", 17, hour), part(pair(minutes), "m", 13, minute)]
        if (minutes > 0)
            return [part(minutes, "m", 17, minute), part(pair(seconds % 60), "s", 14, "#8a8a8a")]
        return [part("<1", "m", 17, minute)]
    }

    function tooltipLine(title, value, seconds) {
        const duration = countdown(seconds).map(p => p.digits + p.suffix).join(" ")
        return title + ": " + (value < 0 ? qsTr("Unavailable") : qsTr("%1 left").arg(percent(value)))
                + (duration ? qsTr(" · resets in %1").arg(duration) : "")
    }

    function description() {
        const line = tooltipLine("7d", quota, resetSeconds)
        if (fableQuota < 0)
            return line
        return line + "\n" + tooltipLine(qsTr("Fable 7d"), fableQuota, secondsLeft(fable.resets_at))
                + (fable.constraining === true ? qsTr(" · limiting") : "")
    }

    // Keep the track stable across clock ticks. Only a change in the rounded
    // number of lit segments or the tint needs to animate.
    component Track: Item {
        id: track
        required property real fraction
        required property color tint
        property bool behind: false
        readonly property int lit: Math.max(0, Math.round(fraction * gauge.segmentCount))
        readonly property real step: (width + gauge.segmentSpacing) / gauge.segmentCount
        height: 10

        Repeater {
            model: gauge.segmentCount
            delegate: Rectangle {
                id: segment
                required property int index
                readonly property bool active: index < track.lit
                x: Math.round(index * track.step)
                width: Math.max(1, Math.round((index + 1) * track.step) - x - gauge.segmentSpacing)
                height: track.height
                radius: 2
                color: active ? track.tint : track.behind ? "transparent" : "#2b2b2b"
                Behavior on color {
                    enabled: !gauge.reducedMotion
                    ColorAnimation { duration: 110; easing.type: Easing.OutQuad }
                }
            }
        }
        // One small canvas for all dashed Fable outlines. It repaints only
        // on a boundary or geometry change, never for each animation frame.
        Canvas {
            anchors.fill: parent
            visible: track.behind && track.lit < gauge.segmentCount
            onVisibleChanged: if (visible) requestPaint()
            onWidthChanged: if (visible) requestPaint()
            Connections {
                target: track
                function onLitChanged() { if (track.behind) outline.requestPaint() }
                function onTintChanged() { if (track.behind) outline.requestPaint() }
            }
            id: outline
            onPaint: {
                const ctx = getContext("2d")
                ctx.clearRect(0, 0, width, height)
                ctx.lineWidth = 1
                ctx.strokeStyle = track.tint
                ctx.globalAlpha = 0.55
                ctx.setLineDash([1.5, 1.5])
                for (let i = track.lit; i < gauge.segmentCount; ++i) {
                    const left = Math.round(i * track.step)
                    const right = Math.round((i + 1) * track.step) - gauge.segmentSpacing
                    ctx.beginPath()
                    ctx.roundedRect(left + 0.5, 0.5, Math.max(1, right - left - 1), height - 1, 2, 2)
                    ctx.stroke()
                }
            }
        }
    }

    component Duration: Item {
        id: duration
        required property real seconds
        readonly property real displaySeconds: seconds < 3600 ? seconds : Math.floor(seconds / 60) * 60
        property string fallback: "--"
        height: 20
        Row {
            id: pieces
            anchors.centerIn: parent
            spacing: 6
            scale: Math.min(1, duration.width / Math.max(1, implicitWidth))
            Repeater {
                model: gauge.countdown(duration.displaySeconds)
                delegate: Row {
                    id: piece
                    required property var modelData
                    height: 20
                    Text {
                        id: digits
                        y: 16 - baselineOffset
                        text: piece.modelData.digits
                        font.family: IslandTheme.monoFamily
                        font.pixelSize: piece.modelData.size
                        font.weight: Font.DemiBold
                        color: gauge.muted ? "#b6a581" : "#8b8b8b"
                    }
                    Text {
                        y: 16 - baselineOffset
                        text: piece.modelData.suffix
                        font.family: IslandTheme.monoFamily
                        font.pixelSize: piece.modelData.size - 1
                        font.weight: Font.DemiBold
                        color: gauge.muted ? "#b6a581" : piece.modelData.tint
                    }
                }
            }
        }
        Text {
            anchors.centerIn: parent
            visible: duration.seconds < 0
            text: duration.fallback
            textFormat: Text.PlainText
            font.family: IslandTheme.monoFamily
            font.pixelSize: 14
            color: "#888888"
        }
    }

    Item {
        width: parent.width
        height: 20
        visible: gauge.showTokenExpiry
        IslandIcon {
            name: "key"
            size: 13
            color: "#bc66b7"
            anchors.verticalCenter: parent.verticalCenter
        }
        Track {
            x: gauge.labelWidth
            anchors.verticalCenter: parent.verticalCenter
            width: gauge.trackWidth
            fraction: gauge.tokenExpiry.lifetime_ms > 0
                ? Math.min(1, 1000 * gauge.expirySeconds / gauge.tokenExpiry.lifetime_ms) : 0
            tint: "#b25bad"
        }
        Duration {
            anchors.right: parent.right
            width: gauge.trackWidth
            seconds: gauge.expirySeconds === 0 ? -1 : gauge.expirySeconds
            fallback: gauge.expirySeconds === 0 ? qsTr("Expired") : "--"
        }
    }

    Text {
        y: gauge.rowOffset + 2
        text: qsTr("7d")
        font.family: IslandTheme.monoFamily
        font.pixelSize: 14
        font.weight: Font.DemiBold
        color: "#909090"
    }
    Track {
        visible: gauge.fableQuota >= 0
        x: gauge.labelWidth + 3
        y: gauge.rowOffset + 3
        width: gauge.trackWidth
        fraction: gauge.fableQuota
        tint: gauge.fableTint
        behind: true
    }
    Track {
        id: quotaBar
        x: gauge.labelWidth
        y: gauge.rowOffset
        width: gauge.trackWidth
        fraction: gauge.quota
        tint: gauge.quotaTint
    }
    Track {
        id: timeBar
        anchors.right: parent.right
        y: gauge.rowOffset
        width: gauge.trackWidth
        fraction: Math.min(1, gauge.resetSeconds / 604800)
        tint: gauge.muted ? "#9e917b" : "#5984dd"
    }
    Row {
        anchors.horizontalCenter: quotaBar.horizontalCenter
        y: gauge.rowOffset + 16 + gauge.peek
        height: 20
        spacing: 6
        scale: Math.min(1, quotaBar.width / Math.max(1, implicitWidth))
        Text {
            y: 16 - baselineOffset
            text: gauge.quotaText
            font.family: IslandTheme.monoFamily
            font.pixelSize: 14
            font.weight: Font.DemiBold
            color: gauge.quotaTint
        }
        Text {
            y: 16 - baselineOffset
            visible: gauge.fableQuota >= 0
            text: gauge.fableText
            font.family: IslandTheme.monoFamily
            font.pixelSize: 11
            font.weight: Font.DemiBold
            color: gauge.fableTint
        }
    }
    Duration {
        y: gauge.rowOffset + 16 + gauge.peek
        width: gauge.trackWidth
        anchors.horizontalCenter: timeBar.horizontalCenter
        seconds: gauge.resetSeconds
        fallback: gauge.weekly.reset_text || "--"
    }
}
