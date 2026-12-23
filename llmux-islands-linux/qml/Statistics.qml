pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Basic as Basic
import QtQuick.Layouts

Basic.Page {
    id: statisticsPage
    objectName: "statistics-surface"
    title: qsTr("Statistics")
    padding: 0
    palette.window: IslandTheme.panel
    palette.windowText: IslandTheme.primaryText
    palette.text: IslandTheme.primaryText
    palette.buttonText: IslandTheme.primaryText
    background: Rectangle { color: IslandTheme.panel }

    property var uiState: ({})
    property bool snapshotMode: false
    property bool advancedVisible: false
    property bool receiptSnapshotMode: false
    property int selectedSection: 0
    property alias snapshotReceiptTarget: receiptEvidenceSection
    signal dispatchRequested(string action, string payloadJson)

    readonly property var statistics: objectOrEmpty(uiState.statistics)
    readonly property var overview: objectOrEmpty(statistics.overview)
    readonly property var models: arrayOrEmpty(statistics.models)
    readonly property var clients: arrayOrEmpty(statistics.clients)
    readonly property var health: arrayOrEmpty(statistics.health)
    readonly property var heatmaps: arrayOrEmpty(statistics.heatmaps)
    readonly property var activityReceipts: arrayOrEmpty(statistics.activity_receipts)
    readonly property var verificationReceipts: arrayOrEmpty(uiState.verification_receipts)
    readonly property var dataQuality: objectOrEmpty(statistics.data_quality)
    readonly property var connection: objectOrEmpty(uiState.connection)
    readonly property var accounts: arrayOrEmpty(objectOrEmpty(uiState.usage).accounts)
    readonly property var settings: objectOrEmpty(uiState.settings)
    readonly property var accountRows: joinAccounts(health, accounts)
    readonly property string warningText: summarizeHealth(accountRows)
    readonly property var topModels: models.slice().sort(compareModels).slice(0, 3)
    readonly property bool effectiveAdvancedVisible: advancedVisible || receiptSnapshotMode
    readonly property bool online: uiState.lifecycle === "ready"
    readonly property bool offline: uiState.lifecycle === "offline" || uiState.lifecycle === "fatal"
    // Core publishes a schema-valid all-zero overview before a first receipt.
    readonly property bool hasDashboard: online || (isNumber(connection.last_success_ms) && connection.last_success_ms > 0)
    readonly property bool clientCosts: clients.some(row => clientCost(row.cost_usd, row.priced) !== "")
    readonly property bool clientDates: clients.some(row => row.last_seen_ms > 0)
    readonly property string unavailableText: qsTr("Unavailable")
    readonly property bool compact: width < 400
    readonly property bool narrow: width < 310
    readonly property real preferredContentHeight: headerColumn.height + 10 + statisticsContent.implicitHeight + 4
    readonly property color cardColor: Qt.rgba(1, 1, 1, 0.055)
    readonly property bool reduced: snapshotMode || IslandTheme.motion(statisticsPage, 1) === 0
    readonly property bool blocksIslandClose: removeDialog.visible

    property string expandedModel: ""
    property string expandedClient: ""
    property string expandedAccount: ""
    property string expandedReceipt: ""
    property string expandedVerification: ""
    property string removalId: ""
    readonly property bool anonymous: settings.email_anonymous === true
    property bool removalAnonymous: false
    readonly property var pendingAccount: removalId && anonymous === removalAnonymous
        ? accounts.find(row => row.id === removalId) : null
    onAnonymousChanged: {
        // A literal account name can equal a handle from the other mode.
        expandedAccount = ""
        if (removalId) {
            removalId = ""
            removeDialog.reject()
        }
    }
    property int rowLimit: 48
    property int activityLimit: 11
    property int verificationLimit: 8
    property double liveNow: Date.now()
    readonly property double nowMs: snapshotMode && hasValue(connection.last_success_ms)
        ? Number(connection.last_success_ms) : liveNow
    onSelectedSectionChanged: {
        rowLimit = 48
        scroller.contentY = 0
        if (!reduced)
            reveal.restart()
    }
    onAdvancedVisibleChanged: {
        expandedModel = advancedVisible && topModels.length > 0 ? modelIdentity(topModels[0]) : ""
    }

    Timer {
        interval: 1000
        repeat: true
        running: statisticsPage.visible && statisticsPage.enabled && !statisticsPage.snapshotMode && statisticsPage.online
        onTriggered: statisticsPage.liveNow = Date.now()
    }
    function arrayLikeLength(value) {
        if (Array.isArray(value))
            return value.length
        if (value === null || value === undefined || typeof value !== "object")
            return -1
        var length = Number(value.length)
        return isFinite(length) && length >= 0 && Math.floor(length) === length
                ? length : -1
    }

    function arrayOrEmpty(value) {
        var length = arrayLikeLength(value)
        if (length < 0)
            return []
        if (Array.isArray(value))
            return value
        var result = []
        for (var index = 0; index < length; index += 1)
            result.push(value[index])
        return result
    }

    function objectOrEmpty(value) {
        return value !== null && value !== undefined
                && typeof value === "object" && arrayLikeLength(value) < 0 ? value : ({})
    }

    function hasValue(value) {
        return value !== null && value !== undefined && value !== ""
    }

    function hasOwn(value, key) {
        return value !== null && value !== undefined
                && typeof value === "object"
                && Object.prototype.hasOwnProperty.call(value, key)
    }

    function firstAvailable(value, keys) {
        var source = objectOrEmpty(value)
        for (var index = 0; index < keys.length; index += 1) {
            if (hasValue(source[keys[index]]))
                return source[keys[index]]
        }
        return null
    }

    function isNumber(value) {
        return hasValue(value) && isFinite(Number(value))
    }

    function optionalText(value) {
        return hasValue(value) ? String(value) : unavailableText
    }

    function optionalNumber(value, suffix) {
        if (!isNumber(value))
            return unavailableText
        const n = Number(value)
        const scale = n >= 1e9 ? 1e9 : n >= 1e6 ? 1e6 : n >= 1e3 ? 1e3 : 1
        const compact = scale === 1 ? String(n)
            : (n / scale).toFixed(n / scale >= 100 ? 0 : 1)
                + (scale === 1e9 ? "B" : scale === 1e6 ? "M" : "k")
        return compact + (suffix || "")
    }

    function currency(value) {
        if (!isNumber(value))
            return unavailableText
        const n = Number(value)
        return "$" + (n >= 1000 ? optionalNumber(Math.round(n)) : n.toFixed(n < 10 ? 2 : 0))
    }

    // Legacy zero placeholders stay blank. An explicit false means the
    // amount is only a subtotal, not that the client was free.
    function clientCost(value, priced) {
        if (!Number.isFinite(value) || value < 0 || (value === 0 && priced !== true))
            return hasValue(priced) ? "—" : ""
        const amount = value > 0 && value < 0.01 ? "<$0.01" : currency(value)
        return priced === false ? amount + "+?" : amount
    }

    function tokenTotal(row) {
        if (isNumber(row.tokens))
            return Number(row.tokens)
        return isNumber(row.tokens_in) && isNumber(row.tokens_out)
            ? Number(row.tokens_in) + Number(row.tokens_out) : undefined
    }

    function errorRate() {
        if (!isNumber(overview.errors) || !isNumber(overview.requests))
            return unavailableText
        return (100 * Number(overview.errors) / Math.max(1, Number(overview.requests))).toFixed(1) + "%"
    }

    function optionalTime(value) {
        if (!isNumber(value) || value <= 0)
            return ""
        return Qt.formatDateTime(new Date(Number(value)), "yyyy-MM-dd hh:mm:ss")
    }

    function intervalLabel(seconds) {
        const n = Math.max(0, Math.floor(seconds))
        if (n < 60) return n + "s"
        if (n < 3600) return Math.floor(n / 60) + "m"
        if (n < 86400) return Math.floor(n / 3600) + "h"
        return Math.floor(n / 86400) + "d"
    }

    function ago(ms) {
        return isNumber(ms) && ms > 0 ? intervalLabel((nowMs - ms) / 1000) : ""
    }

    function duration(ms) {
        if (!isNumber(ms) || ms < 0)
            return ""
        return ms < 1000 ? Math.round(ms) + "ms" : (ms / 1000).toFixed(1) + "s"
    }

    function modelIdentity(row) {
        return JSON.stringify([row.group, row.model])
    }

    function compareModels(a, b) {
        const difference = (tokenTotal(b) ?? -1) - (tokenTotal(a) ?? -1)
        return difference !== 0 ? difference : modelIdentity(a).localeCompare(modelIdentity(b))
    }

    function quality(key) {
        const label = dataQuality[key]
        if (typeof label === "string" && label.length)
            return label
        const fallback = {
            model_usage: qsTr("hydrated activity/runtime"),
            windowed: qsTr("best effort"),
            cost: qsTr("API-equivalent estimate"),
            cache: qsTr("missing fields shown as unavailable")
        }
        return firstAvailable(label, ["label", "message", "status", "quality"]) || fallback[key]
    }

    function accountLabel(value) {
        if (settings.email_anonymous === true && String(value).includes("@"))
            return qsTr("Anonymous account")
        return optionalText(value)
    }

    function clientLabel(value) {
        if (!hasValue(value))
            return unavailableText
        const text = String(value).trim()
        if (!text.startsWith("{") && !text.startsWith("["))
            return accountLabel(text)
        // Some clients identify themselves with a structured metadata blob.
        // Only the short device and session identifiers are presentation data.
        try {
            const metadata = JSON.parse(text)
            const id = typeof metadata.device_id === "string" ? metadata.device_id.trim() : ""
            if (!id)
                return qsTr("Unknown client")
            const device = id.length > 12 ? id.slice(0, 8) + "…" + id.slice(-4) : id
            const session = typeof metadata.session_id === "string" ? metadata.session_id.trim() : ""
            return device + (session ? qsTr(" · sess %1").arg(session.slice(0, 4)) : "")
        } catch (_) {
            return qsTr("Unknown client")
        }
    }

    function joinAccounts(rows, tiles) {
        const keyed = new Map(tiles.map(tile => [tile.id, tile]))
        return (rows.length ? rows : tiles).map(row => {
            const tile = keyed.get(row.id)
            const gauges = arrayOrEmpty(tile?.gauges).filter(gauge => gauge.available === true)
            return { row: row, tile: tile, gauges: gauges }
        })
    }

    function overQuota(gauge) {
        return gauge.used_fraction > 0.9 && (gauge.kind === "seven_day"
            || (gauge.kind === "fable_weekly" && gauge.constraining === true))
    }

    function summarizeHealth(rows) {
        let auth = 0
        let quota = 0
        for (const item of arrayOrEmpty(rows)) {
            if (item.row.status === "auth_failed")
                auth += 1
            else if (item.gauges.some(overQuota))
                quota += 1
        }
        const warnings = []
        if (auth)
            warnings.push(auth === 1 ? qsTr("1 account auth failed") : qsTr("%1 accounts auth failed").arg(auth))
        if (quota)
            warnings.push(quota === 1 ? qsTr("1 account over 90% quota") : qsTr("%1 accounts over 90% quota").arg(quota))
        return warnings.join(" · ")
    }

    function healthSummaryReason(row) {
        if (hasValue(row.blocked_reason) && row.blocked_reason !== "paused")
            return row.blocked_reason
        if (row.status === "auth_failed")
            return qsTr("Login expired")
        return row.healthy === false && !row.paused ? optionalText(row.status) : ""
    }

    function accountActionEnabled(tile) {
        return online && !!tile && hasValue(tile.id) && !tile.busy_action && !uiState.operation
    }

    function providerMark(provider) {
        switch (provider) {
        case "claude": return "qrc:/providers/claude.svg"
        case "codex": return "qrc:/providers/codex.svg"
        case "gemini": return "qrc:/providers/gemini.png"
        default: return ""
        }
    }

    function groupColor(group) {
        return group === "codex" ? "#5799ff" : IslandTheme.amber
    }

    function receiptLabel(receipt) {
        const label = firstAvailable(receipt, ["message", "model", "path", "method", "kind"])
        const client = receipt.client_name ? String(receipt.client_name).trim().split(/\s+/)[0].slice(0, 4) : ""
        return (client ? client + " " : "") + optionalText(label)
    }

    function receiptTail(receipt) {
        if (receipt.kind === "in_flight")
            return duration(receipt.elapsed_ms) || qsTr("in flight")
        const values = []
        const tokens = objectOrEmpty(receipt.tokens)
        if (isNumber(tokens.input) && isNumber(tokens.output))
            values.push(optionalNumber(tokens.input) + "→" + optionalNumber(tokens.output))
        if (isNumber(receipt.cost_usd))
            values.push(currency(receipt.cost_usd))
        if (isNumber(receipt.duration_ms))
            values.push(duration(receipt.duration_ms))
        return values.join("  ")
    }

    function receiptStatus(receipt) {
        if (receipt.kind === "in_flight") return "···"
        if (receipt.kind === "note") return qsTr("note")
        return hasValue(receipt.status) ? String(receipt.status) : ""
    }

    function receiptBackground(receipt) {
        return receipt.kind !== "note" && receipt.endpoint === "open_ai" ? "#282828"
            : receipt.kind !== "note" && receipt.endpoint === "google" ? "#1c2434" : "transparent"
    }

    function receiptColor(receipt) {
        if (receipt.kind === "in_flight") return IslandTheme.amber
        if (hasValue(receipt.status))
            return receipt.status < 400 ? IslandTheme.green : receipt.status < 500 ? IslandTheme.amber : IslandTheme.red
        return receipt.error ? IslandTheme.red : IslandTheme.tertiaryText
    }

    function outcomeColor(outcome) {
        return outcome === "succeeded" ? IslandTheme.green
            : outcome === "failed" ? IslandTheme.red : IslandTheme.amber
    }

    function renderedHeatmapCellCount() {
        let count = 0
        for (let i = 0; i < heatRows.count; i++)
            count += heatRows.itemAt(i)?.cellCount ?? 0
        return count
    }

    function renderedServingAccountCount() {
        let count = 0
        for (let i = 0; i < modelRows.count; i++)
            count += modelRows.itemAt(i)?.servingCount ?? 0
        return count
    }

    function renderedVerificationReceiptCount() {
        return verificationRows.count
    }

    component StatText: Text {
        font.family: IslandTheme.monoFamily
        font.pixelSize: 9
        font.weight: Font.Medium
        color: IslandTheme.secondaryText
        textFormat: Text.PlainText
        verticalAlignment: Text.AlignVCenter
        elide: Text.ElideMiddle
        Layout.minimumWidth: 0
    }

    component SectionLabel: StatText {
        font.capitalization: Font.AllUppercase
        font.letterSpacing: 0.8
        font.weight: Font.DemiBold
        color: IslandTheme.tertiaryText
        height: 11
    }

    component Caption: StatText {
        font.family: IslandTheme.fontFamily
        font.pixelSize: 9
        color: IslandTheme.tertiaryText
        elide: Text.ElideRight
    }

    component Metric: StatText {
        visible: text.length > 0
        horizontalAlignment: Text.AlignRight
        font.weight: Font.DemiBold
        color: IslandTheme.tertiaryText
    }

    component DetailText: StatText {
        width: parent ? parent.width : implicitWidth
        visible: text.length > 0
        font.pixelSize: 10
        wrapMode: Text.Wrap
        elide: Text.ElideNone
    }

    component Arrow: IslandIcon {
        required property bool expanded
        name: "chevron-down"
        size: 10
        weight: 1.8
        color: IslandTheme.tertiaryText
        rotation: expanded ? 180 : 0
        Behavior on rotation {
            enabled: !statisticsPage.reduced
            NumberAnimation { duration: 135; easing.type: Easing.OutCubic }
        }
    }

    component LineButton: Basic.Button {
        id: button
        padding: 0
        hoverEnabled: true
        focusPolicy: Qt.StrongFocus
        Keys.onReturnPressed: click()
        Keys.onEnterPressed: click()
        background: Rectangle {
            radius: 7
            color: button.down ? IslandTheme.surfaceHover : button.hovered ? IslandTheme.surface : "transparent"
            border.width: button.visualFocus ? 1 : 0
            border.color: IslandTheme.focus
            Behavior on color {
                enabled: !statisticsPage.reduced
                ColorAnimation { duration: IslandTheme.hoverDuration }
            }
        }
    }

    // Allocate detail controls only for expanded rows. A poll can reorder the
    // collection, so selection is held by the page and keyed by model or account.
    component DetailRow: Basic.Control {
        id: entry
        required property string label
        required property bool expanded
        property int rowHeight: 30
        property alias header: trigger.contentItem
        property alias details: detailsLoader.sourceComponent
        property alias detailItem: detailsLoader.item
        property alias triggerName: trigger.objectName
        signal activated()
        width: parent ? parent.width : 0
        padding: 0
        bottomPadding: expanded ? 8 : 0
        background: Rectangle {
            color: entry.expanded ? IslandTheme.surfaceHover : statisticsPage.cardColor
            radius: 8
        }

        contentItem: Column {
            spacing: 1
            LineButton {
                id: trigger
                width: parent.width
                height: entry.rowHeight
                horizontalPadding: 8
                Accessible.name: entry.label
                Accessible.description: entry.expanded ? qsTr("Collapse details") : qsTr("Expand details")
                onClicked: entry.activated()
            }
            Loader {
                id: detailsLoader
                x: 8
                width: Math.max(0, parent.width - 16)
                active: entry.expanded
                visible: active
                onLoaded: if (!statisticsPage.reduced) appear.restart()
                NumberAnimation {
                    id: appear
                    target: detailsLoader
                    property: "opacity"
                    from: 0.4
                    to: 1
                    duration: 100
                    easing.type: Easing.OutCubic
                }
            }
        }
    }

    // Pixelate a safe alias, never an unmasked address. The same label is
    // used for accessibility and confirmation when anonymity is enabled.
    component AccountLabel: Item {
        id: aliasLabel
        required property string label
        readonly property bool masked: statisticsPage.settings.email_anonymous === true && label.includes("@")
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        implicitHeight: 14
        implicitWidth: nameText.implicitWidth
        StatText {
            id: nameText
            anchors.fill: parent
            text: statisticsPage.accountLabel(aliasLabel.label)
            font.pixelSize: 11
            font.weight: Font.DemiBold
            color: "#dedede"
        }
        ShaderEffectSource {
            anchors.fill: parent
            sourceItem: aliasLabel.masked ? nameText : null
            visible: aliasLabel.masked
            hideSource: true
            smooth: false
            textureSize: Qt.size(Math.max(1, Math.floor(width / 4)), 4)
        }
    }

    component GroupBadge: Rectangle {
        required property string group
        readonly property color ink: statisticsPage.groupColor(group)
        implicitWidth: Math.min(76, badge.implicitWidth + 10)
        implicitHeight: 14
        radius: height / 2
        color: Qt.rgba(ink.r, ink.g, ink.b, 0.16)
        visible: group.length > 0
        StatText {
            id: badge
            anchors.centerIn: parent
            width: parent.width - 8
            text: parent.group.toUpperCase()
            color: parent.ink
            font.pixelSize: 8
            font.weight: Font.Bold
            horizontalAlignment: Text.AlignHCenter
        }
    }

    component SummaryCard: Rectangle {
        id: summary
        required property string label
        required property string value
        property string caption: ""
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        Layout.alignment: Qt.AlignVCenter
        implicitHeight: caption ? 61 : 48
        radius: 8
        color: statisticsPage.cardColor
        Column {
            width: parent.width - 16
            anchors.centerIn: parent
            spacing: 3
            SectionLabel {
                width: parent.width
                font.pixelSize: 8
                font.letterSpacing: 0.6
                text: summary.label
            }
            StatText {
                width: parent.width
                text: summary.value
                color: IslandTheme.primaryText
                font.pixelSize: 15
                font.weight: Font.DemiBold
                fontSizeMode: Text.HorizontalFit
                minimumPixelSize: 9
            }
            Caption {
                width: parent.width
                visible: summary.caption.length > 0
                text: summary.caption
                font.pixelSize: 8
                fontSizeMode: Text.HorizontalFit
                minimumPixelSize: 7
            }
        }
    }

    component Dot: Rectangle {
        implicitWidth: IslandTheme.statusDot
        implicitHeight: implicitWidth
        radius: width / 2
    }

    component Gauge: RowLayout {
        id: meter
        required property var gauge
        readonly property bool fable: gauge.kind === "fable_weekly"
        readonly property bool warning: fable ? gauge.constraining === true : gauge.used_fraction >= 0.9
        readonly property real fraction: Math.max(0, Math.min(1, gauge.used_fraction))
        spacing: 4
        StatText {
            text: meter.fable ? "Fab" : "7d"
            color: IslandTheme.tertiaryText
            font.pixelSize: 8
            font.weight: Font.DemiBold
        }
        Rectangle {
            visible: !statisticsPage.compact
            implicitWidth: 44
            implicitHeight: 3
            radius: 1.5
            color: IslandTheme.surfaceRaised
            Rectangle {
                width: meter.fraction * parent.width
                height: parent.height
                radius: 1.5
                color: meter.warning ? IslandTheme.red : "#a8a8a8"
                Behavior on width {
                    enabled: !statisticsPage.reduced
                    NumberAnimation { duration: 155; easing.type: Easing.OutCubic }
                }
            }
        }
        Metric {
            text: Math.round(meter.fraction * 100) + "%"
            color: meter.warning ? IslandTheme.red : "#acacac"
            Layout.preferredWidth: 28
        }
    }

    // Keep the header and section selector reachable while a long list scrolls.
    Column {
        id: headerColumn
        width: parent.width
        spacing: 10

        RowLayout {
            width: parent.width - 4
            x: 2
            height: 24
            spacing: IslandTheme.spaceSm
            StatText {
                text: qsTr("Statistics")
                color: IslandTheme.primaryText
                font.family: IslandTheme.fontFamily
                font.pixelSize: IslandTheme.titleSize
                font.weight: IslandTheme.fontFamily === "Inter" ? Font.DemiBold : Font.Bold
            }
            LineButton {
                id: advanced
                objectName: "statistics-advanced-disclosure"
                text: qsTr("Advanced")
                Accessible.name: qsTr("Show advanced statistics")
                checkable: true
                checked: statisticsPage.effectiveAdvancedVisible
                onClicked: statisticsPage.advancedVisible = checked
                ToolTip.text: checked ? qsTr("Hide details") : qsTr("Show details")
                ToolTip.visible: hovered
                ToolTip.delay: 400
                Layout.preferredHeight: 24
                contentItem: Row {
                    spacing: 5
                    Dot {
                        anchors.verticalCenter: parent.verticalCenter
                        color: statisticsPage.online ? IslandTheme.green
                            : statisticsPage.offline ? IslandTheme.red : IslandTheme.tertiaryText
                    }
                    StatText {
                        anchors.verticalCenter: parent.verticalCenter
                        text: statisticsPage.online ? String(statisticsPage.accountRows.length)
                            : statisticsPage.offline ? qsTr("offline") : qsTr("connecting…")
                        font.pixelSize: 10
                        color: advanced.hovered ? IslandTheme.primaryText : IslandTheme.tertiaryText
                    }
                    Arrow {
                        anchors.verticalCenter: parent.verticalCenter
                        expanded: advanced.checked
                        opacity: advanced.hovered || advanced.visualFocus || advanced.checked ? 1 : 0
                    }
                }
            }
            Item { Layout.fillWidth: true }
            IslandButton {
                id: refreshButton
                objectName: "statistics-refresh"
                Layout.preferredWidth: 24
                Layout.preferredHeight: 24
                display: AbstractButton.IconOnly
                icon.name: "refresh"
                icon.width: 12
                text: qsTr("Refresh statistics")
                Accessible.name: text
                ToolTip.visible: hovered
                ToolTip.delay: 350
                ToolTip.text: text
                onClicked: {
                    statisticsPage.dispatchRequested("refresh", "{}")
                    if (!statisticsPage.reduced) spin.restart()
                }
                NumberAnimation {
                    id: spin
                    target: refreshButton
                    property: "rotation"
                    from: 0
                    to: 360
                    duration: 295
                    easing.type: Easing.OutCubic
                }
            }
        }

        Rectangle {
            id: tabs
            objectName: "statistics-section-picker"
            width: parent.width
            height: 27
            radius: height / 2
            color: statisticsPage.cardColor
            readonly property int gap: 3
            readonly property real cell: (width - 5 * gap) / 4
            readonly property var labels: [qsTr("Overview"), qsTr("Models"), qsTr("Clients"), qsTr("Health")]

            Rectangle {
                x: tabs.gap + (tabs.cell + tabs.gap) * statisticsPage.selectedSection
                y: tabs.gap
                width: tabs.cell
                height: parent.height - 2 * tabs.gap
                radius: height / 2
                color: "#44300b"
                Behavior on x {
                    enabled: !statisticsPage.reduced
                    NumberAnimation { duration: 145; easing.type: Easing.OutCubic }
                }
            }
            Row {
                x: tabs.gap
                y: tabs.gap
                spacing: tabs.gap
                Repeater {
                    id: tabButtons
                    model: tabs.labels
                    delegate: LineButton {
                        id: tab
                        required property int index
                        required property string modelData
                        readonly property bool selected: index === statisticsPage.selectedSection
                        objectName: "statistics-tab-" + index
                        width: tabs.cell
                        height: tabs.height - 2 * tabs.gap
                        text: modelData
                        Accessible.role: Accessible.PageTab
                        Accessible.name: text
                        Accessible.selected: selected
                        onClicked: statisticsPage.selectedSection = index
                        function moveTo(next) {
                            const button = tabButtons.itemAt((next + 4) % 4)
                            button.forceActiveFocus(Qt.TabFocusReason)
                            statisticsPage.selectedSection = button.index
                        }
                        Keys.onLeftPressed: moveTo(index - 1)
                        Keys.onRightPressed: moveTo(index + 1)
                        contentItem: StatText {
                            text: tab.text.toUpperCase()
                            horizontalAlignment: Text.AlignHCenter
                            font.letterSpacing: statisticsPage.narrow ? 0 : 0.6
                            font.pixelSize: 9
                            minimumPixelSize: 7
                            fontSizeMode: Text.HorizontalFit
                            font.weight: Font.DemiBold
                            color: tab.selected ? IslandTheme.amber : tab.hovered
                                ? IslandTheme.primaryText : IslandTheme.tertiaryText
                        }
                    }
                }
            }
        }
    }

    Flickable {
        id: scroller
        anchors.top: headerColumn.bottom
        anchors.topMargin: 10
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        contentWidth: width
        contentHeight: statisticsContent.implicitHeight + 4
        flickableDirection: Flickable.VerticalFlick
        boundsBehavior: Flickable.StopAtBounds
        clip: true
        onContentHeightChanged: if (contentY > Math.max(0, contentHeight - height)) returnToBounds()

        ScrollBar.vertical: Basic.ScrollBar {
            id: rail
            width: 3
            padding: 0
            policy: ScrollBar.AsNeeded
            background: null
            contentItem: Rectangle {
                radius: 2
                color: IslandTheme.borderStrong
                opacity: rail.active && rail.size < 0.999 ? 1 : 0
            }
        }

        Column {
            id: statisticsContent
            // Keep the thumb in its own gutter when a short display scrolls.
            width: Math.max(0, scroller.width - 4)
            spacing: IslandTheme.spaceMd

            transform: Translate { id: sectionOffset }
            ParallelAnimation {
                id: reveal
                NumberAnimation {
                    target: statisticsContent
                    property: "opacity"
                    from: 0.78
                    to: 1
                    duration: 105
                    easing.type: Easing.OutCubic
                }
                NumberAnimation {
                    target: sectionOffset
                    property: "y"
                    from: 3
                    to: 0
                    duration: 130
                    easing.type: Easing.OutCubic
                }
            }

            Column {
                width: parent.width
                objectName: "statistics-no-dashboard"
                visible: !statisticsPage.hasDashboard
                topPadding: 24
                bottomPadding: 24
                spacing: 8
                IslandIcon {
                    anchors.horizontalCenter: parent.horizontalCenter
                    name: statisticsPage.offline ? "warning" : "stats"
                    size: 26
                    color: statisticsPage.offline ? IslandTheme.red : IslandTheme.tertiaryText
                }
                StatText {
                    width: parent.width
                    text: statisticsPage.offline ? qsTr("llmux not reachable") : qsTr("No statistics yet")
                    font.family: IslandTheme.fontFamily
                    font.pixelSize: 13
                    horizontalAlignment: Text.AlignHCenter
                }
                Caption {
                    width: parent.width
                    text: statisticsPage.connection.error || qsTr("Waiting for a dashboard update")
                    font.pixelSize: 10
                    horizontalAlignment: Text.AlignHCenter
                }
            }

            IslandInlineMessage {
                width: parent.width
                objectName: "statistics-last-dashboard"
                visible: statisticsPage.offline && statisticsPage.hasDashboard
                text: [qsTr("Offline · showing the last dashboard"), statisticsPage.connection.error]
                    .filter(Boolean).join(" · ")
            }

            LineButton {
                id: alert
                objectName: "statistics-health-warning"
                width: parent.width
                height: 30
                visible: statisticsPage.hasDashboard && statisticsPage.selectedSection === 0 && !statisticsPage.receiptSnapshotMode
                    && statisticsPage.warningText.length > 0
                horizontalPadding: IslandTheme.spaceSm
                Accessible.name: statisticsPage.warningText
                onClicked: statisticsPage.selectedSection = 3
                contentItem: RowLayout {
                    spacing: IslandTheme.spaceSm
                    IslandIcon { name: "warning"; size: 12; color: IslandTheme.amber; weight: 2 }
                    StatText {
                        Layout.fillWidth: true
                        text: statisticsPage.warningText
                        font.family: IslandTheme.fontFamily
                        font.pixelSize: 11
                        font.weight: Font.DemiBold
                        color: IslandTheme.primaryText
                    }
                }
                background: Rectangle {
                    radius: 8
                    color: alert.hovered ? "#452c00" : "#332100"
                    border.color: alert.visualFocus ? IslandTheme.focus : "#856000"
                }
            }

            GridLayout {
                objectName: "statistics-overview"
                width: parent.width
                visible: statisticsPage.hasDashboard && statisticsPage.selectedSection === 0 && !statisticsPage.receiptSnapshotMode
                columns: statisticsPage.compact ? 2 : 4
                columnSpacing: IslandTheme.spaceSm
                rowSpacing: IslandTheme.spaceSm
                uniformCellWidths: true
                SummaryCard {
                    label: qsTr("Requests")
                    value: statisticsPage.optionalNumber(statisticsPage.overview.requests)
                }
                SummaryCard {
                    label: qsTr("Tokens")
                    value: statisticsPage.optionalNumber(statisticsPage.tokenTotal(statisticsPage.overview))
                }
                SummaryCard {
                    label: qsTr("Cost")
                    value: statisticsPage.currency(statisticsPage.overview.cost_usd)
                    caption: statisticsPage.quality("cost")
                }
                SummaryCard {
                    label: qsTr("Errors")
                    value: statisticsPage.errorRate()
                    caption: statisticsPage.hasValue(statisticsPage.overview.errors)
                        ? statisticsPage.optionalNumber(statisticsPage.overview.errors)
                            + (statisticsPage.overview.errors === 1 ? qsTr(" error") : qsTr(" errors")) : ""
                }
            }

            StatText {
                width: parent.width
                visible: statisticsPage.advancedVisible && statisticsPage.hasDashboard && statisticsPage.selectedSection === 0
                text: qsTr("Input %1   Output %2   OK %3   In flight %4   RPM %5")
                    .arg(statisticsPage.optionalNumber(statisticsPage.overview.tokens_in))
                    .arg(statisticsPage.optionalNumber(statisticsPage.overview.tokens_out))
                    .arg(statisticsPage.optionalNumber(statisticsPage.overview.ok))
                    .arg(statisticsPage.optionalNumber(statisticsPage.overview.in_flight))
                    .arg(statisticsPage.optionalNumber(statisticsPage.overview.rpm_5m))
                wrapMode: Text.Wrap
                elide: Text.ElideNone
            }

            Column {
                id: roster
                width: parent.width
                spacing: 6
                readonly property bool detailed: statisticsPage.selectedSection === 3
                visible: statisticsPage.hasDashboard && !statisticsPage.receiptSnapshotMode && (detailed
                    || (statisticsPage.selectedSection === 0 && statisticsPage.accountRows.length > 0))
                objectName: detailed ? "statistics-health" : "statistics-account-overview"
                SectionLabel { text: roster.detailed ? qsTr("Account health") : qsTr("Accounts") }
                Column {
                    width: parent.width
                    spacing: IslandTheme.spaceXs
                    Repeater {
                        id: accountRepeater
                        model: roster.visible ? statisticsPage.accountRows.slice(0, statisticsPage.rowLimit) : []
                        delegate: DetailRow {
                            id: account
                            required property var modelData
                            required property int index
                            readonly property var row: modelData.row
                            readonly property var tile: modelData.tile
                            readonly property var gauges: modelData.gauges.filter(gauge =>
                                gauge.kind === "seven_day" || (gauge.kind === "fable_weekly"
                                    && (roster.detailed || statisticsPage.settings.show_fable_weekly !== false)))
                            readonly property string problem: statisticsPage.healthSummaryReason(row)
                            readonly property bool authError: row.status === "auth_failed"
                            readonly property bool warning: gauges.some(gauge => gauge.kind === "seven_day"
                                ? gauge.used_fraction >= 0.9 : gauge.constraining === true)
                            readonly property string key: row.id || ""
                            readonly property string mark: statisticsPage.providerMark(tile?.provider)
                            triggerName: "statistics-account-" + index
                            label: statisticsPage.accountLabel(row.display_name)
                            expanded: key.length > 0 && statisticsPage.expandedAccount === key
                            rowHeight: (roster.detailed ? 30 : 26) + (problem ? 15 : 0)
                                + (statisticsPage.narrow && gauges.length ? 15 : 0)
                            onActivated: statisticsPage.expandedAccount = expanded ? "" : key

                            header: ColumnLayout {
                                spacing: 0
                                RowLayout {
                                    Layout.fillWidth: true
                                    spacing: IslandTheme.spaceSm
                                    Dot {
                                        color: account.authError || account.row.healthy === false ? IslandTheme.red
                                            : account.warning ? IslandTheme.amber : IslandTheme.green
                                    }
                                    Item {
                                        visible: !roster.detailed && account.tile !== undefined
                                        Layout.preferredWidth: 11
                                        Layout.preferredHeight: 11
                                        Image {
                                            anchors.fill: parent
                                            source: account.mark
                                            sourceSize: Qt.size(24, 24)
                                            fillMode: Image.PreserveAspectFit
                                            smooth: true
                                        }
                                        StatText {
                                            anchors.centerIn: parent
                                            visible: !account.mark
                                            text: String(account.tile?.provider ?? "").slice(0, 1).toUpperCase()
                                        }
                                    }
                                    AccountLabel { label: statisticsPage.optionalText(account.row.display_name) }
                                    Repeater {
                                        model: roster.detailed || statisticsPage.narrow ? [] : account.gauges
                                        delegate: Gauge {
                                            required property var modelData
                                            gauge: modelData
                                        }
                                    }
                                    Metric {
                                        text: roster.detailed && !statisticsPage.narrow ? account.quotaText() : ""
                                    }
                                    RowLayout {
                                        visible: roster.detailed && account.row.in_flight > 0
                                        spacing: 2
                                        IslandIcon { name: "play"; size: 8 }
                                        Metric { text: statisticsPage.optionalNumber(account.row.in_flight) }
                                    }
                                    Arrow { visible: roster.detailed; expanded: account.expanded }
                                }
                                Metric {
                                    Layout.alignment: Qt.AlignRight
                                    text: statisticsPage.narrow ? account.quotaText() : ""
                                }
                                StatText {
                                    visible: account.problem.length > 0
                                    Layout.fillWidth: true
                                    Layout.leftMargin: 14
                                    color: IslandTheme.amber
                                    text: account.problem
                                }
                            }

                            function quotaText() {
                                return gauges.map(gauge => (gauge.kind === "seven_day" ? "7d " : "Fab ")
                                    + Math.round(100 * gauge.used_fraction) + "%").join(" · ")
                            }

                            details: Column {
                                spacing: 5
                                DetailText {
                                    text: [account.label, account.row.status,
                                        account.row.credential_type || account.row.kind,
                                        account.tile?.current ? qsTr("current") : "",
                                        account.row.paused ? qsTr("paused") : ""]
                                        .filter(Boolean).join(" · ")
                                }
                                DetailText {
                                    text: [account.row.blocked_reason, account.row.cooldown_source,
                                        statisticsPage.optionalTime(account.row.cooldown_until_ms)]
                                        .filter(Boolean).join(" · ")
                                    color: IslandTheme.amber
                                }
                                DetailText {
                                    text: account.row.token_expires_at_ms > 0
                                        ? qsTr("Token expiry  %1").arg(statisticsPage.optionalTime(account.row.token_expires_at_ms))
                                        : ""
                                }
                                DetailText {
                                    text: account.row.last_refresh_ms > 0
                                        ? qsTr("Last refresh  %1").arg(statisticsPage.optionalTime(account.row.last_refresh_ms))
                                        : ""
                                }
                                Flow {
                                    width: parent.width
                                    visible: !!account.tile
                                    spacing: IslandTheme.spaceSm
                                    IslandButton {
                                        text: account.row.paused ? qsTr("Resume") : qsTr("Pause")
                                        enabled: statisticsPage.accountActionEnabled(account.tile)
                                        onClicked: if (statisticsPage.accountActionEnabled(account.tile))
                                            statisticsPage.dispatchRequested("pause_account_requested",
                                                JSON.stringify({ account: account.key, paused: !account.row.paused }))
                                    }
                                    IslandButton {
                                        objectName: "statistics-request-removal"
                                        text: qsTr("Remove…")
                                        destructive: true
                                        enabled: statisticsPage.accountActionEnabled(account.tile)
                                        onClicked: {
                                            statisticsPage.removalAnonymous = statisticsPage.anonymous
                                            statisticsPage.removalId = account.key
                                            removeDialog.open()
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Caption { visible: accountRepeater.count === 0; text: qsTr("No connected accounts") }
                    IslandButton {
                        visible: accountRepeater.count < statisticsPage.accountRows.length
                        text: qsTr("Show more accounts")
                        onClicked: statisticsPage.rowLimit += 48
                    }
                }
            }

            Column {
                id: modelBlock
                objectName: "statistics-models"
                width: parent.width
                spacing: 6
                readonly property bool all: statisticsPage.selectedSection === 1
                visible: statisticsPage.hasDashboard && !statisticsPage.receiptSnapshotMode && (all
                    || (statisticsPage.selectedSection === 0 && statisticsPage.models.length > 0))
                SectionLabel { text: modelBlock.all ? qsTr("Models") : qsTr("Top models") }
                Column {
                    width: parent.width
                    spacing: IslandTheme.spaceXs
                    Repeater {
                        id: modelRows
                        model: !modelBlock.visible ? [] : modelBlock.all
                            ? statisticsPage.models.slice(0, statisticsPage.rowLimit) : statisticsPage.topModels
                        delegate: DetailRow {
                            id: modelCard
                            required property var modelData
                            required property int index
                            readonly property var row: modelData
                            readonly property string key: statisticsPage.modelIdentity(row)
                            readonly property var serving: statisticsPage.arrayOrEmpty(row.accounts)
                            readonly property int servingCount: detailItem?.renderedAccounts ?? 0
                            label: statisticsPage.optionalText(row.model)
                            triggerName: "statistics-model-" + index
                            expanded: statisticsPage.expandedModel === key
                            onActivated: statisticsPage.expandedModel = expanded ? "" : key
                            header: RowLayout {
                                spacing: IslandTheme.spaceSm
                                GroupBadge { group: modelCard.row.group || "" }
                                StatText {
                                    Layout.fillWidth: true
                                    text: modelCard.label
                                    color: "#dedede"
                                    font.weight: Font.DemiBold
                                    font.pixelSize: 11
                                }
                                Metric {
                                    Layout.preferredWidth: 58
                                    text: statisticsPage.narrow ? ""
                                        : statisticsPage.optionalNumber(statisticsPage.tokenTotal(modelCard.row), " tok")
                                }
                                Metric {
                                    Layout.preferredWidth: 54
                                    text: statisticsPage.compact ? "" : statisticsPage.optionalNumber(modelCard.row.requests, " req")
                                }
                                Metric {
                                    Layout.preferredWidth: 44
                                    text: !statisticsPage.narrow && statisticsPage.isNumber(modelCard.row.cost_usd)
                                        ? statisticsPage.currency(modelCard.row.cost_usd) : ""
                                }
                                Arrow { expanded: modelCard.expanded }
                            }

                            details: Column {
                                spacing: 5
                                readonly property int renderedAccounts: served.count
                                DetailText {
                                    text: [modelCard.row.group, modelCard.label].filter(Boolean).join(" · ")
                                }
                                DetailText {
                                    text: qsTr("OK %1   errors %2   in flight %3   last %4")
                                        .arg(statisticsPage.optionalNumber(modelCard.row.ok))
                                        .arg(statisticsPage.optionalNumber(modelCard.row.errors))
                                        .arg(statisticsPage.optionalNumber(modelCard.row.in_flight))
                                        .arg(statisticsPage.ago(modelCard.row.last_used_ms) || statisticsPage.unavailableText)
                                }
                                DetailText {
                                    text: qsTr("%1 req   input %2   output %3")
                                        .arg(statisticsPage.optionalNumber(modelCard.row.requests))
                                        .arg(statisticsPage.optionalNumber(modelCard.row.tokens_in))
                                        .arg(statisticsPage.optionalNumber(modelCard.row.tokens_out))
                                        + (statisticsPage.isNumber(modelCard.row.cost_usd)
                                            ? "   " + statisticsPage.currency(modelCard.row.cost_usd) : "")
                                }
                                DetailText {
                                    text: [statisticsPage.hasValue(modelCard.row.cache_read)
                                        ? qsTr("Cache read %1").arg(statisticsPage.optionalNumber(modelCard.row.cache_read)) : "",
                                        statisticsPage.hasValue(modelCard.row.cache_creation)
                                            ? qsTr("Cache create %1").arg(statisticsPage.optionalNumber(modelCard.row.cache_creation)) : ""]
                                        .filter(Boolean).join("   ")
                                }
                                DetailText {
                                    text: statisticsPage.arrayOrEmpty(modelCard.row.efforts)
                                        .concat(statisticsPage.arrayOrEmpty(modelCard.row.endpoints))
                                        .map(item => item.label + " " + statisticsPage.optionalNumber(item.requests, " req"))
                                        .join("   ")
                                }
                                Repeater {
                                    id: served
                                    model: modelCard.serving
                                    delegate: RowLayout {
                                        id: serving
                                        required property var modelData
                                        width: parent.width
                                        spacing: 8
                                        AccountLabel { label: statisticsPage.optionalText(serving.modelData.display_name) }
                                        Metric { text: statisticsPage.optionalNumber(serving.modelData.requests, " req") }
                                        Metric { text: statisticsPage.optionalNumber(statisticsPage.tokenTotal(serving.modelData), " tok") }
                                        Metric {
                                            text: statisticsPage.compact ? ""
                                                : qsTr("%1 ok · %2 err")
                                                    .arg(statisticsPage.optionalNumber(serving.modelData.ok))
                                                    .arg(statisticsPage.optionalNumber(serving.modelData.errors))
                                        }
                                    }
                                }
                                Caption { width: parent.width; text: statisticsPage.quality("cache") }
                            }
                        }
                    }
                    Caption { visible: modelRows.count === 0; text: qsTr("No model usage yet") }
                    Caption { width: parent.width; text: statisticsPage.quality("model_usage") }
                    IslandButton {
                        visible: modelBlock.all && modelRows.count < statisticsPage.models.length
                        text: qsTr("Show more models")
                        onClicked: statisticsPage.rowLimit += 48
                    }
                }
            }

            Column {
                id: clientBlock
                objectName: "statistics-clients"
                width: parent.width
                visible: statisticsPage.hasDashboard && statisticsPage.selectedSection === 2
                spacing: 6
                SectionLabel { text: qsTr("Clients") }
                Column {
                    width: parent.width
                    spacing: IslandTheme.spaceXs
                    Repeater {
                        id: clientRows
                        model: clientBlock.visible ? statisticsPage.clients.slice(0, statisticsPage.rowLimit) : []
                        delegate: DetailRow {
                            id: clientCard
                            required property var modelData
                            required property int index
                            readonly property var row: modelData
                            readonly property string key: String(row.client ?? "")
                            readonly property string costText: statisticsPage.clientCost(clientCard.row.cost_usd, clientCard.row.priced)
                            label: statisticsPage.clientLabel(row.client)
                            triggerName: "statistics-client-" + index
                            expanded: key.length > 0 && statisticsPage.expandedClient === key
                            onActivated: statisticsPage.expandedClient = expanded ? "" : key
                            header: RowLayout {
                                spacing: IslandTheme.spaceSm
                                StatText {
                                    Layout.fillWidth: true
                                    text: clientCard.label
                                    color: "#dedede"
                                    font.pixelSize: 11
                                    font.weight: Font.DemiBold
                                }
                                Metric {
                                    Layout.preferredWidth: 54
                                    text: statisticsPage.optionalNumber(clientCard.row.requests, " req")
                                }
                                Metric {
                                    Layout.preferredWidth: 58
                                    text: statisticsPage.narrow ? ""
                                        : statisticsPage.optionalNumber(statisticsPage.tokenTotal(clientCard.row), " tok")
                                }
                                Metric {
                                    Layout.preferredWidth: 44
                                    text: statisticsPage.narrow ? "" : statisticsPage.optionalNumber(clientCard.row.errors, " err")
                                    color: clientCard.row.errors > 0 ? IslandTheme.red : IslandTheme.tertiaryText
                                }
                                Metric {
                                    objectName: "statistics-client-cost-" + clientCard.index
                                    Layout.preferredWidth: 54
                                    visible: !statisticsPage.compact && statisticsPage.clientCosts
                                    text: clientCard.costText
                                }
                                Metric {
                                    Layout.preferredWidth: 30
                                    visible: !statisticsPage.compact && statisticsPage.clientDates
                                    text: statisticsPage.ago(clientCard.row.last_seen_ms)
                                }
                            }
                            details: Column {
                                spacing: 4
                                DetailText { text: clientCard.label }
                                DetailText {
                                    text: qsTr("%1 req   %2 OK   %3 errors   input %4   output %5")
                                        .arg(statisticsPage.optionalNumber(clientCard.row.requests))
                                        .arg(statisticsPage.optionalNumber(clientCard.row.ok))
                                        .arg(statisticsPage.optionalNumber(clientCard.row.errors))
                                        .arg(statisticsPage.optionalNumber(clientCard.row.tokens_in))
                                        .arg(statisticsPage.optionalNumber(clientCard.row.tokens_out))
                                }
                                DetailText {
                                    objectName: "statistics-client-cost-detail-" + clientCard.index
                                    text: [clientCard.costText, statisticsPage.optionalTime(clientCard.row.last_seen_ms)]
                                        .filter(Boolean).join("   ")
                                }
                            }
                        }
                    }
                    Caption { text: qsTr("No client data"); visible: clientRows.count === 0 }
                    IslandButton {
                        visible: clientRows.count < statisticsPage.clients.length
                        text: qsTr("Show more clients")
                        onClicked: statisticsPage.rowLimit += 48
                    }
                }
            }

            Column {
                id: heatBlock
                objectName: "statistics-heatmaps"
                width: parent.width
                spacing: 6
                visible: statisticsPage.hasDashboard && statisticsPage.selectedSection === 0 && !statisticsPage.receiptSnapshotMode
                    && statisticsPage.heatmaps.length > 0
                SectionLabel { text: qsTr("Token heat") }
                Rectangle {
                    width: parent.width
                    height: heatContent.implicitHeight + 16
                    radius: 8
                    color: statisticsPage.cardColor
                    Column {
                        id: heatContent
                        anchors.centerIn: parent
                        width: parent.width - 16
                        spacing: 5
                        Repeater {
                            id: heatRows
                            model: heatBlock.visible ? statisticsPage.heatmaps : []
                            delegate: RowLayout {
                                id: heatRow
                                required property var modelData
                                readonly property var heatmap: modelData
                                readonly property var cells: statisticsPage.arrayOrEmpty(heatmap.cells).slice()
                                    .sort((a, b) => (statisticsPage.tokenTotal(b) ?? -1) - (statisticsPage.tokenTotal(a) ?? -1))
                                    .slice(0, 24)
                                readonly property int cellCount: cellRepeater.count
                                readonly property real peak: cells.length ? Math.max(1, statisticsPage.tokenTotal(cells[0]) ?? 1) : 1
                                width: parent.width
                                spacing: 6
                                StatText {
                                    Layout.preferredWidth: 28
                                    color: IslandTheme.tertiaryText
                                    font.pixelSize: 10
                                    text: statisticsPage.optionalText(heatRow.heatmap.window)
                                }
                                Flow {
                                    Layout.fillWidth: true
                                    Layout.minimumWidth: 0
                                    Layout.preferredHeight: childrenRect.height
                                    spacing: 2
                                    Repeater {
                                        id: cellRepeater
                                        model: heatRow.cells
                                        delegate: Rectangle {
                                            id: square
                                            required property var modelData
                                            readonly property var cell: modelData
                                            readonly property color ink: statisticsPage.groupColor(cell.group)
                                            readonly property real intensity: (statisticsPage.tokenTotal(cell) ?? 0) / heatRow.peak
                                            width: 10
                                            height: 10
                                            radius: 2
                                            color: Qt.rgba(ink.r, ink.g, ink.b, 0.20 + 0.80 * intensity)
                                            border.width: hover.hovered || square.activeFocus ? 1 : 0
                                            border.color: "#ffffff"
                                            focusPolicy: Qt.StrongFocus
                                            readonly property string description: qsTr("%1 · %2 · %3\n%4 tok · %5 req · %6 errors")
                                                .arg(statisticsPage.optionalText(cell.group))
                                                .arg(statisticsPage.optionalText(cell.model))
                                                .arg(statisticsPage.accountLabel(cell.account_display))
                                                .arg(statisticsPage.optionalNumber(statisticsPage.tokenTotal(cell)))
                                                .arg(statisticsPage.optionalNumber(cell.requests))
                                                .arg(statisticsPage.optionalNumber(cell.errors))
                                            Accessible.name: description
                                            Accessible.role: Accessible.StaticText
                                            HoverHandler { id: hover }
                                            Basic.ToolTip {
                                                visible: hover.hovered || square.activeFocus
                                                delay: 160
                                                contentItem: StatText {
                                                    text: square.description
                                                    color: IslandTheme.primaryText
                                                    font.pixelSize: 10
                                                    wrapMode: Text.Wrap
                                                    width: Math.min(320, implicitWidth)
                                                }
                                                background: Rectangle { color: IslandTheme.popover; radius: 6 }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Caption { width: parent.width; text: statisticsPage.quality("windowed") }
                    }
                }
            }

            Column {
                id: receiptEvidenceSection
                objectName: "statistics-activity-receipts"
                width: parent.width
                spacing: 12
                visible: statisticsPage.selectedSection === 0
                Column {
                    id: activity
                    width: parent.width
                    spacing: 6
                    visible: statisticsPage.activityReceipts.length > 0
                    SectionLabel { text: qsTr("Recent activity") }
                    Rectangle {
                        width: parent.width
                        height: requestList.implicitHeight + 16
                        color: statisticsPage.cardColor
                        radius: 8
                        Column {
                            id: requestList
                            x: 8
                            y: 8
                            width: parent.width - 16
                            spacing: 4
                            Repeater {
                                id: receipts
                                model: activity.visible ? statisticsPage.activityReceipts.slice(0, statisticsPage.activityLimit) : []
                                delegate: Column {
                                    id: request
                                    required property var modelData
                                    required property int index
                                    readonly property var receipt: modelData
                                    readonly property string key: String(receipt.receipt_id ?? "")
                                    readonly property bool expanded: key.length > 0 && statisticsPage.expandedReceipt === key
                                    readonly property var tokens: statisticsPage.objectOrEmpty(receipt.tokens)
                                    readonly property var cache: statisticsPage.objectOrEmpty(receipt.cache)
                                    readonly property bool note: receipt.kind === "note"
                                    width: parent.width
                                    spacing: 5

                                    LineButton {
                                        id: requestButton
                                        objectName: "statistics-request-" + request.index
                                        width: parent.width
                                        height: 12
                                        Accessible.name: statisticsPage.receiptLabel(request.receipt)
                                        onClicked: statisticsPage.expandedReceipt = request.expanded ? "" : request.key
                                        background: Rectangle {
                                            color: statisticsPage.receiptBackground(request.receipt)
                                            border.width: requestButton.visualFocus ? 1 : 0
                                            border.color: IslandTheme.focus
                                            Rectangle {
                                                anchors.fill: parent
                                                color: requestButton.hovered ? IslandTheme.surfaceHover : "transparent"
                                            }
                                        }
                                        contentItem: RowLayout {
                                            spacing: 6
                                            Metric {
                                                Layout.preferredWidth: 30
                                                text: statisticsPage.ago(request.receipt.occurred_at_ms)
                                            }
                                            StatText {
                                                Layout.preferredWidth: 28
                                                text: statisticsPage.receiptStatus(request.receipt)
                                                color: statisticsPage.receiptColor(request.receipt)
                                                font.weight: Font.DemiBold
                                            }
                                            StatText {
                                                Layout.fillWidth: true
                                                text: statisticsPage.receiptLabel(request.receipt)
                                            }
                                            Metric {
                                                Layout.maximumWidth: request.width * 0.44
                                                text: statisticsPage.narrow ? "" : statisticsPage.receiptTail(request.receipt)
                                            }
                                        }
                                    }

                                    Loader {
                                        width: parent.width
                                        visible: active
                                        active: request.expanded
                                        sourceComponent: Column {
                                            spacing: 4
                                            DetailText {
                                                text: [statisticsPage.optionalTime(request.receipt.occurred_at_ms),
                                                    request.receipt.method, request.receipt.path, request.receipt.status]
                                                    .filter(statisticsPage.hasValue).join("  ")
                                            }
                                            DetailText {
                                                text: [request.receipt.message, request.receipt.account_display
                                                    ? statisticsPage.accountLabel(request.receipt.account_display) : "",
                                                    request.receipt.provider, request.receipt.model, request.receipt.effort,
                                                    request.receipt.fast ? qsTr("fast") : "", request.receipt.endpoint]
                                                    .filter(statisticsPage.hasValue).join(" · ")
                                            }
                                            DetailText {
                                                text: [statisticsPage.isNumber(request.tokens.input)
                                                    ? qsTr("Input %1").arg(statisticsPage.optionalNumber(request.tokens.input)) : "",
                                                    statisticsPage.isNumber(request.tokens.output)
                                                        ? qsTr("Output %1").arg(statisticsPage.optionalNumber(request.tokens.output)) : "",
                                                    statisticsPage.isNumber(request.cache.read)
                                                        ? qsTr("Cache read %1").arg(statisticsPage.optionalNumber(request.cache.read)) : "",
                                                    statisticsPage.isNumber(request.cache.creation)
                                                        ? qsTr("Cache create %1").arg(statisticsPage.optionalNumber(request.cache.creation)) : "",
                                                    statisticsPage.isNumber(request.receipt.cost_usd)
                                                        ? statisticsPage.currency(request.receipt.cost_usd) : "",
                                                    statisticsPage.duration(request.receipt.elapsed_ms ?? request.receipt.duration_ms)]
                                                    .filter(Boolean).join("   ")
                                            }
                                        }
                                    }
                                }
                            }
                            IslandButton {
                                visible: statisticsPage.activityReceipts.length > receipts.count
                                text: qsTr("Show more activity")
                                onClicked: statisticsPage.activityLimit += 24
                            }
                        }
                    }
                }

                Column {
                    id: verification
                    visible: statisticsPage.verificationReceipts.length > 0
                    width: parent.width
                    spacing: 6
                    SectionLabel { text: qsTr("Verification receipts") }
                    Rectangle {
                        width: parent.width
                        height: verificationList.implicitHeight + 16
                        color: statisticsPage.cardColor
                        radius: 8
                        Column {
                            id: verificationList
                            x: 8
                            y: 8
                            width: parent.width - 16
                            spacing: 4
                            Repeater {
                                id: verificationRows
                                model: verification.visible
                                    ? statisticsPage.verificationReceipts.slice(-statisticsPage.verificationLimit).reverse() : []
                                delegate: Column {
                                    id: result
                                    required property var modelData
                                    required property int index
                                    readonly property var receipt: modelData
                                    readonly property string key: String(receipt.id ?? "")
                                    readonly property bool expanded: key !== "" && key === statisticsPage.expandedVerification
                                    width: parent.width
                                    spacing: 5
                                    LineButton {
                                        objectName: "statistics-verification-" + result.index
                                        width: parent.width
                                        height: 12
                                        Accessible.name: [result.receipt.operation, result.receipt.outcome, result.receipt.message].join(" ")
                                        onClicked: statisticsPage.expandedVerification = result.expanded ? "" : result.key
                                        contentItem: RowLayout {
                                            spacing: 6
                                            Metric {
                                                Layout.preferredWidth: 30
                                                text: statisticsPage.ago(result.receipt.finished_at_ms)
                                            }
                                            Rectangle {
                                                Layout.preferredWidth: 9
                                                Layout.preferredHeight: 9
                                                radius: 4.5
                                                color: statisticsPage.outcomeColor(result.receipt.outcome)
                                                IslandIcon {
                                                    anchors.centerIn: parent
                                                    name: result.receipt.outcome === "succeeded" ? "check"
                                                        : result.receipt.outcome === "no_change" ? "minus" : "close"
                                                    size: 7
                                                    weight: 2.6
                                                    color: "#101010"
                                                }
                                            }
                                            StatText {
                                                text: statisticsPage.optionalText(result.receipt.operation).replace(/_/g, " ")
                                                color: "#d2d2d2"
                                                font.weight: Font.DemiBold
                                                Layout.maximumWidth: Math.max(55, result.width * 0.23)
                                            }
                                            StatText {
                                                text: result.receipt.target_display || ""
                                                visible: !!text && !statisticsPage.compact
                                                color: IslandTheme.tertiaryText
                                                Layout.maximumWidth: result.width * 0.25
                                            }
                                            Metric {
                                                Layout.fillWidth: true
                                                text: result.receipt.message || ""
                                                color: result.receipt.outcome === "failed"
                                                    ? IslandTheme.red : IslandTheme.tertiaryText
                                            }
                                        }
                                    }
                                    DetailText {
                                        visible: result.expanded || result.receipt.outcome === "failed"
                                        text: [result.receipt.outcome, result.receipt.target_display, result.receipt.message,
                                            statisticsPage.optionalTime(result.receipt.started_at_ms),
                                            statisticsPage.optionalTime(result.receipt.finished_at_ms)]
                                            .filter(statisticsPage.hasValue).join(" · ")
                                    }
                                }
                            }
                            IslandButton {
                                visible: statisticsPage.verificationReceipts.length > verificationRows.count
                                text: qsTr("Show more results")
                                onClicked: statisticsPage.verificationLimit += 16
                            }
                        }
                    }
                }
            }
        }
    }

    // Keep keyboard navigation inside the visible part of a long dashboard.
    Connections {
        target: statisticsPage.Window.window
        function onActiveFocusItemChanged() {
            const item = target.activeFocusItem
            let node = item
            while (node && node !== statisticsContent)
                node = node.parent
            if (!node)
                return
            const offset = item.mapToItem(statisticsContent, 0, 0).y
            if (offset < scroller.contentY)
                scroller.contentY = Math.max(0, offset - 6)
            else if (offset + item.height > scroller.contentY + scroller.height)
                scroller.contentY = Math.max(0, offset + item.height - scroller.height + 6)
        }
    }

    IslandDialog {
        id: removeDialog
        objectName: "statistics-remove-confirmation"
        modal: true
        focus: true
        parent: Overlay.overlay
        anchors.centerIn: parent
        width: Math.min(390, Math.max(150, statisticsPage.width - 32))
        title: qsTr("Remove account?")
        standardButtons: Dialog.Cancel | Dialog.Ok
        onOpened: standardButton(Dialog.Ok).text = qsTr("Remove")
        onRejected: statisticsPage.removalId = ""
        onAccepted: {
            if (statisticsPage.accountActionEnabled(statisticsPage.pendingAccount))
                statisticsPage.dispatchRequested("remove_account_confirmed",
                    JSON.stringify({ account: statisticsPage.pendingAccount.id }))
            statisticsPage.removalId = ""
        }
        contentItem: ColumnLayout {
            StatText {
                Layout.fillWidth: true
                text: statisticsPage.pendingAccount
                    ? qsTr("Remove %1 from llmux? This cannot be undone.").arg(statisticsPage.accountLabel(statisticsPage.pendingAccount.display_name))
                    : qsTr("The selected account is no longer available.")
                font.family: IslandTheme.fontFamily
                font.pixelSize: 12
                wrapMode: Text.Wrap
                elide: Text.ElideNone
            }
        }
    }
}
