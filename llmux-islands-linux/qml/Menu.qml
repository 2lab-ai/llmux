pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Basic as Basic
import QtQuick.Layouts
import org.kde.kirigami as Kirigami

Basic.Page {
    id: menuPage
    objectName: "menu-surface"

    padding: IslandTheme.spaceSm
    font.family: IslandTheme.fontFamily
    palette.window: IslandTheme.panel
    palette.windowText: IslandTheme.primaryText
    palette.text: IslandTheme.primaryText
    palette.buttonText: IslandTheme.primaryText
    palette.base: IslandTheme.field
    palette.highlight: IslandTheme.primaryText
    palette.highlightedText: IslandTheme.panel
    background: Rectangle { color: IslandTheme.panel }

    property var uiState: ({})
    // Kept as shell-facing compatibility inputs while canonical state remains authoritative.
    property string surfaceMode: ""
    property bool autostartEnabled: false
    property bool advancedVisible: false
    property bool connectionExpanded: advancedVisible
    property bool eventsExpanded: advancedVisible
    readonly property bool incomingConnection: Window.window?.openConnectionSettings === true
    onIncomingConnectionChanged: if (incomingConnection) Qt.callLater(revealConnection)
    onVisibleChanged: if (visible && incomingConnection) Qt.callLater(revealConnection)

    function revealConnection() {
        if (!visible || !incomingConnection)
            return
        Window.window.openConnectionSettings = false
        connectionExpanded = true
        Qt.callLater(function() {
            if (!menuPage.visible || !menuPage.connectionExpanded)
                return
            connectionHostField.forceActiveFocus(Qt.TabFocusReason)
            list.contentY = Math.max(0, Math.min(connectionDisclosure.y,
                list.contentHeight - list.height))
        })
    }

    readonly property bool blocksIslandClose: eventEditor.visible || eventRemoveConfirmation.visible
        || channelChangeConfirmation.visible || screenSelector.popup.visible
        || soundSelector.popup.visible || connectionSchemeSelector.popup.visible
    property bool showTokenExpiry: false
    signal tokenExpiryRequested(bool enabled)
    signal dispatchRequested(string action, string payloadJson)

    readonly property string unavailableText: qsTr("Unavailable")
    readonly property var settings: objectOrEmpty(uiState.settings)
    readonly property var connection: objectOrEmpty(uiState.connection)
    readonly property var operation: objectOrEmpty(uiState.operation)
    readonly property var windowState: objectOrEmpty(uiState.window)
    readonly property var screens: arrayOrEmpty(settings.screens)
    readonly property var sounds: arrayOrEmpty(settings.sounds)
    readonly property var events: arrayOrEmpty(settings.events)
    readonly property var autostart: objectOrEmpty(settings.autostart)
    readonly property var maintenance: objectOrEmpty(settings.maintenance)
    readonly property var capabilities: objectOrEmpty(settings.capabilities)
    readonly property var verificationReceipts: arrayOrEmpty(uiState.verification_receipts)
    readonly property var menuReceiptItems: receiptsForMenu(verificationReceipts)
    readonly property var visibleMenuReceiptItems: advancedVisible
        ? menuReceiptItems : failedReceipts(menuReceiptItems)
    readonly property string currentChannel: optionalText(maintenance.channel)
    readonly property string aboutIslandsVersion: optionalText(maintenance.islands_version)
    readonly property string aboutDaemonVersion: optionalText(connection.daemon_version)
    readonly property string aboutLicense: optionalText(maintenance.license)
    readonly property string aboutSourceUrl: optionalText(maintenance.source_url)
    readonly property string aboutReleasesUrl: hasValue(maintenance.source_url)
        ? String(maintenance.source_url).replace(/\/$/, "") + "/releases" : ""
    readonly property real preferredContentHeight: menuContent.implicitHeight + topPadding + bottomPadding

    property string connectionValidationMessage: ""
    property string connectionSchemeDraft: endpointScheme(connection.endpoint_display)
    property bool clearApiKeyRequested: false
    property string pendingChannel: ""
    property var pendingEvent: ({})

    title: qsTr("Menu")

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
            && typeof value === "object" && arrayLikeLength(value) < 0 ? value : {}
    }

    function hasOwn(value, key) {
        return value !== null
            && typeof value === "object"
            && Object.prototype.hasOwnProperty.call(value, key)
    }

    function hasValue(value) {
        return value !== undefined && value !== null && String(value).length > 0
    }

    function optionalText(value) {
        return hasValue(value) ? String(value) : ""
    }

    function displayText(value) {
        var text = optionalText(value)
        return text.length > 0 ? text : unavailableText
    }

    function optionId(option, index) {
        var item = objectOrEmpty(option)
        if (hasValue(item.id))
            return String(item.id)
        if (hasValue(item.key))
            return String(item.key)
        if (hasValue(item.value))
            return String(item.value)
        return ""
    }

    function optionLabel(option, index) {
        var item = objectOrEmpty(option)
        if (hasValue(item.label))
            return String(item.label)
        if (hasValue(item.name))
            return String(item.name)
        var id = optionId(option, index)
        return id.length > 0 ? id : unavailableText
    }

    function selectedOptionIndex(options, explicitId) {
        var selectedId = optionalText(explicitId)
        for (var index = 0; index < options.length; index += 1) {
            var option = objectOrEmpty(options[index])
            if (selectedId.length > 0 && optionId(option, index) === selectedId)
                return index
            if (selectedId.length === 0 && option.selected === true)
                return index
        }
        return -1
    }

    function isOperationBusy(kind) {
        return optionalText(operation.id).length > 0
            && optionalText(operation.kind) === kind
    }

    function endpointHost(endpoint) {
        var value = optionalText(endpoint).trim()
        var scheme = value.indexOf("://")
        if (scheme >= 0)
            value = value.substring(scheme + 3)
        var terminator = value.search(/[/?#]/)
        if (terminator >= 0)
            value = value.substring(0, terminator)
        if (value.charAt(0) === "[") {
            var bracket = value.indexOf("]")
            return bracket > 0 ? value.substring(1, bracket) : ""
        }
        var firstColon = value.indexOf(":")
        var lastColon = value.lastIndexOf(":")
        return firstColon > 0 && firstColon === lastColon
            ? value.substring(0, firstColon) : value
    }

    function endpointScheme(endpoint) {
        var value = optionalText(endpoint).trim().toLowerCase()
        return value.indexOf("https://") === 0 ? "https" : "http"
    }

    function endpointPort(endpoint) {
        var value = optionalText(endpoint).trim()
        var scheme = value.indexOf("://")
        if (scheme >= 0)
            value = value.substring(scheme + 3)
        var terminator = value.search(/[/?#]/)
        if (terminator >= 0)
            value = value.substring(0, terminator)
        if (value.charAt(0) === "[") {
            var bracket = value.indexOf("]")
            return bracket >= 0 && value.charAt(bracket + 1) === ":"
                ? value.substring(bracket + 2) : ""
        }
        var firstColon = value.indexOf(":")
        var lastColon = value.lastIndexOf(":")
        return firstColon > 0 && firstColon === lastColon
            ? value.substring(lastColon + 1) : ""
    }

    function isLoopbackHost(host) {
        var value = host.trim().toLowerCase()
        if (value.charAt(0) === "[" && value.charAt(value.length - 1) === "]")
            value = value.substring(1, value.length - 1)
        return value === "localhost" || value === "::1"
            || value.indexOf("127.") === 0
    }

    function validateConnectionDraft(scheme, host, port) {
        if (scheme !== "http" && scheme !== "https")
            return qsTr("Scheme must be HTTP or HTTPS")
        if (host.trim().length === 0)
            return qsTr("Host is required")
        if (/\s|[/@?#]/.test(host))
            return qsTr("Host must not contain spaces, credentials, paths, or query data")
        if (scheme === "http" && !isLoopbackHost(host))
            return qsTr("Remote daemons require HTTPS")
        if (!/^\d+$/.test(port.trim()))
            return qsTr("Port must be a number")
        var portValue = Number(port)
        if (portValue < 1 || portValue > 65535)
            return qsTr("Port must be between 1 and 65535")
        return ""
    }

    function applyConnectionDraft() {
        connectionValidationMessage = validateConnectionDraft(
            connectionSchemeDraft,
            connectionHostField.text,
            connectionPortField.text
        )
        if (connectionValidationMessage.length > 0)
            return

        var payload = {
            "host": connectionHostField.text.trim(),
            "port": Number(connectionPortField.text),
            "scheme": connectionSchemeDraft
        }
        var key = connectionApiKeyField.text
        if (clearApiKeyRequested) {
            payload.api_key_mode = "clear"
        } else if (key.length > 0) {
            payload.api_key_mode = "replace"
            payload.api_key = key
        } else {
            payload.api_key_mode = "keep"
        }
        dispatchRequested("connection_apply_requested", JSON.stringify(payload))
        connectionApiKeyField.text = ""
        clearApiKeyRequested = false
        key = ""
    }

    function parseCompactTimestamp(value) {
        var match = /^(\d{4})(\d{2})(\d{2})(\d{2})(\d{2})$/.exec(value)
        if (match === null)
            return NaN
        var year = Number(match[1])
        var month = Number(match[2])
        var day = Number(match[3])
        var hour = Number(match[4])
        var minute = Number(match[5])
        var parsed = new Date(year, month - 1, day, hour, minute)
        var instant = parsed.getTime()
        if (parsed.getFullYear() !== year
                || parsed.getMonth() !== month - 1
                || parsed.getDate() !== day
                || parsed.getHours() !== hour
                || parsed.getMinutes() !== minute)
            return NaN
        return instant
    }

    function parseRfc3339Timestamp(value) {
        var pattern = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/
        if (!pattern.test(value))
            return NaN
        var instant = Date.parse(value)
        return isNaN(instant) ? NaN : instant
    }

    function parseEventTimestamp(value) {
        var compact = parseCompactTimestamp(value)
        return isNaN(compact) ? parseRfc3339Timestamp(value) : compact
    }

    function validateEventDraft(id, from, to, content) {
        if (id.trim().length === 0)
            return qsTr("Event ID is required")
        if (content.trim().length === 0)
            return qsTr("Event content is required")
        var fromInstant = parseEventTimestamp(from.trim())
        var toInstant = parseEventTimestamp(to.trim())
        if (isNaN(fromInstant) || isNaN(toInstant))
            return qsTr("Use YYYYMMDDHHMM or RFC 3339 with a timezone offset")
        if (fromInstant >= toInstant)
            return qsTr("The start must be earlier than the end")
        return ""
    }

    function formatTimestamp(value) {
        if (!hasValue(value))
            return unavailableText
        var instant = Number(value)
        if (!isFinite(instant))
            return unavailableText
        var date = new Date(instant)
        return isNaN(date.getTime()) ? unavailableText : date.toLocaleString()
    }

    function receiptOutcomeColor(outcome) {
        switch (optionalText(outcome)) {
        case "succeeded":
            return IslandTheme.green
        case "failed":
            return IslandTheme.red
        case "cancelled":
            return IslandTheme.amber
        default:
            return IslandTheme.secondaryText
        }
    }

    function receiptsForMenu(receipts) {
        var supported = ["settings", "event", "maintenance", "autostart"]
        var result = []
        for (var index = 0; index < receipts.length; index += 1) {
            var receipt = objectOrEmpty(receipts[index])
            if (supported.indexOf(optionalText(receipt.operation)) >= 0)
                result.push(receipt)
        }
        return result
    }

    function failedReceipts(receipts) {
        return receipts.filter(function(receiptValue) {
            return objectOrEmpty(receiptValue).outcome === "failed"
        })
    }

    function connectionNeedsAttention() {
        return uiState.lifecycle === "offline" || uiState.lifecycle === "fatal"
            || hasValue(connection.error)
            || (connection.remote === true && connection.authenticated !== true)
    }

    function connectionAttentionText() {
        if (hasValue(connection.error))
            return qsTr("Daemon unavailable: %1").arg(connection.error)
        if (connection.remote === true && connection.authenticated !== true)
            return qsTr("Remote daemon authentication is required. Open llmux connection to configure the API key.")
        return qsTr("The llmux daemon is offline. Existing display and startup preferences remain available.")
    }

    function surfaceModeText() {
        var mode = optionalText(capabilities.surface_mode)
        if (mode.length === 0)
            mode = optionalText(capabilities.presentation)
        if (mode.length === 0)
            mode = optionalText(windowState.presentation)
        return mode.length > 0 ? mode.replace(/_/g, " ") : unavailableText
    }

    function capabilityExplanation(name) {
        var capability = objectOrEmpty(capabilities[name])
        if (hasValue(capability.reason))
            return String(capability.reason)
        if (hasOwn(capability, "available"))
            return capability.available ? qsTr("Available") : qsTr("Unavailable on this session")
        return unavailableText
    }

    component MenuLabel: Text {
        textFormat: Text.PlainText
        color: IslandTheme.primaryText
        font.family: IslandTheme.fontFamily
        font.pixelSize: 12
        font.weight: Font.Medium
        verticalAlignment: Text.AlignVCenter
        elide: Text.ElideRight
    }

    component RowBackground: Rectangle {
        required property bool pressed
        required property bool hovered
        required property bool focused
        radius: 8
        color: pressed ? IslandTheme.surfaceRaised
            : hovered ? Qt.rgba(1, 1, 1, 0.08) : "transparent"
        border.color: IslandTheme.focus
        border.width: focused ? 1 : 0
        Behavior on color {
            ColorAnimation { duration: IslandTheme.motion(menuPage, IslandTheme.hoverDuration) }
        }
    }

    component MenuRow: Basic.Button {
        id: row
        required property string symbol
        property string value: ""
        property bool mono: false
        property bool disclosure: false
        property bool expanded: false
        property bool toggle: false
        property bool isOn: false
        property bool destructive: false
        readonly property color ink: destructive ? "#ff6666"
            : hovered || visualFocus ? IslandTheme.primaryText : IslandTheme.secondaryText

        Layout.fillWidth: true
        Layout.minimumWidth: 0
        implicitHeight: IslandTheme.menuRowHeight
        horizontalPadding: IslandTheme.pagePadding
        verticalPadding: 0
        hoverEnabled: true
        focusPolicy: Qt.StrongFocus
        opacity: enabled ? 1 : 0.5
        Accessible.role: toggle ? Accessible.CheckBox : Accessible.Button
        Accessible.checked: toggle && isOn
        Accessible.description: value
        Keys.onReturnPressed: click()
        Keys.onEnterPressed: click()
        contentItem: RowLayout {
            spacing: 10
            scale: row.down ? 0.986 : 1
            Behavior on scale {
                NumberAnimation {
                    duration: IslandTheme.motion(row, row.down ? IslandTheme.pressDuration : IslandTheme.hoverDuration)
                    easing.type: Easing.OutCubic
                }
            }

            IslandIcon {
                name: row.symbol
                size: 14
                weight: 1.35
                Layout.preferredWidth: 16
                color: row.ink
            }

            MenuLabel {
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                text: row.text
                color: row.ink
                font.pixelSize: 13
                font.weight: Font.DemiBold
            }

            Rectangle {
                visible: row.toggle
                implicitWidth: IslandTheme.statusDot
                implicitHeight: implicitWidth
                radius: implicitWidth / 2
                color: row.isOn ? IslandTheme.green : "#555557"
                Behavior on color {
                    ColorAnimation { duration: IslandTheme.motion(row, IslandTheme.hoverDuration) }
                }
            }

            MenuLabel {
                visible: row.toggle || row.value.length > 0
                Layout.maximumWidth: Math.max(32, row.availableWidth * 0.46)
                text: row.toggle ? (row.isOn ? qsTr("On") : qsTr("Off")) : row.value
                font.family: row.mono ? IslandTheme.monoFamily : IslandTheme.fontFamily
                font.pixelSize: row.mono ? 10 : 11
                font.weight: Font.Normal
                elide: Text.ElideMiddle
                color: row.hovered ? IslandTheme.secondaryText : IslandTheme.tertiaryText
            }

            IslandIcon {
                visible: row.disclosure
                name: "chevron-down"
                size: 11
                weight: 1.7
                color: IslandTheme.tertiaryText
                rotation: row.expanded ? 180 : 0
                Behavior on rotation {
                    NumberAnimation {
                        duration: IslandTheme.motion(row, IslandTheme.slideDuration)
                        easing.type: Easing.OutCubic
                    }
                }
            }
        }
        background: RowBackground {
            pressed: row.down
            hovered: row.hovered && row.enabled
            focused: row.visualFocus
        }
    }

    component PickerRow: IslandComboBox {
        id: pick
        required property string symbol
        required property string label
        required property string selectedId
        property bool previewable: false
        signal previewRequested()
        signal picked(string optionId)
        inlinePicker: true
        implicitHeight: IslandTheme.menuRowHeight
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        leftPadding: IslandTheme.pagePadding
        rightPadding: IslandTheme.pagePadding + 21
        Accessible.name: label
        Accessible.description: displayText
        currentIndex: menuPage.selectedOptionIndex(model, selectedId)
        enabled: count > 0 && !menuPage.isOperationBusy("settings")
        displayText: currentIndex < 0 ? menuPage.unavailableText
            : menuPage.optionId(model[currentIndex], currentIndex) === "auto" ? qsTr("Auto")
            : menuPage.optionLabel(model[currentIndex], currentIndex)
        onActivated: function(index) {
            const id = menuPage.optionId(model[index], index)
            if (id.length > 0)
                picked(id)
        }

        contentItem: RowLayout {
            spacing: 10
            IslandIcon {
                name: pick.symbol
                size: 14
                weight: 1.35
                Layout.preferredWidth: 16
                color: pick.hovered ? IslandTheme.primaryText : IslandTheme.secondaryText
            }
            MenuLabel {
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                text: pick.label
                font.pixelSize: 13
                font.weight: Font.DemiBold
                color: pick.hovered || pick.visualFocus ? IslandTheme.primaryText : IslandTheme.secondaryText
            }
            IslandButton {
                objectName: pick.previewable ? "preview-sound" : ""
                visible: pick.previewable
                enabled: pick.currentIndex >= 0
                flat: true
                display: AbstractButton.IconOnly
                icon.name: "play"
                icon.width: 11
                text: qsTr("Preview sound")
                Accessible.name: text
                ToolTip.text: text
                ToolTip.visible: hovered
                ToolTip.delay: 450
                opacity: pick.hovered || visualFocus ? 0.95 : 0.30
                onClicked: pick.previewRequested()
            }
            MenuLabel {
                text: pick.displayText
                color: pick.hovered ? IslandTheme.secondaryText : IslandTheme.tertiaryText
                font.pixelSize: 11
                font.weight: Font.Normal
                Layout.maximumWidth: Math.max(40, pick.availableWidth * 0.36)
                elide: Text.ElideMiddle
            }
        }
        background: RowBackground {
            pressed: pick.down
            hovered: pick.hovered && pick.enabled
            focused: pick.visualFocus
        }
        delegate: IslandItemDelegate {
            required property var modelData
            required property int index
            width: pick.popup.availableWidth
            text: menuPage.optionLabel(modelData, index)
            highlighted: pick.highlightedIndex === index
            selected: pick.currentIndex === index
        }
    }

    component Rule: IslandSeparator {
        Layout.fillWidth: true
        Layout.topMargin: IslandTheme.spaceXs
        Layout.bottomMargin: IslandTheme.spaceXs
    }

    component Disclosure: IslandCard {
        id: disclosure
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        Layout.leftMargin: IslandTheme.pagePadding
        Layout.rightMargin: IslandTheme.pagePadding
        Layout.bottomMargin: IslandTheme.spaceXs
        onVisibleChanged: if (visible) fadeIn.restart()
        NumberAnimation {
            id: fadeIn
            target: disclosure
            property: "opacity"
            from: 0.48
            to: 1
            duration: IslandTheme.motion(disclosure, IslandTheme.hoverDuration)
            easing.type: Easing.OutCubic
        }
    }

    component DetailValue: MenuLabel {
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        font.pixelSize: 11
        wrapMode: Text.Wrap
        elide: Text.ElideNone
        color: IslandTheme.secondaryText
    }

    function keepFocusVisible(item) {
        if (!item || !menuPage.visible)
            return
        let ancestor = item
        while (ancestor && ancestor !== menuContent)
            ancestor = ancestor.parent
        if (!ancestor)
            return
        const y = item.mapToItem(menuContent, 0, 0).y
        if (y < list.contentY)
            list.contentY = Math.max(0, y - 4)
        else if (y + item.height > list.contentY + list.height)
            list.contentY = Math.min(Math.max(0, list.contentHeight - list.height),
                y + item.height - list.height + 4)
    }

    Connections {
        target: menuPage.Window.window
        function onActiveFocusItemChanged() {
            menuPage.keepFocusVisible(menuPage.Window.window.activeFocusItem)
        }
    }

    contentItem: Flickable {
        id: list
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        flickableDirection: Flickable.VerticalFlick
        contentWidth: width
        contentHeight: menuContent.implicitHeight
        onContentHeightChanged: if (contentY > Math.max(0, contentHeight - height)) returnToBounds()
        ScrollBar.vertical: Basic.ScrollBar {
            id: rail
            parent: menuPage
            anchors.right: parent.right
            anchors.rightMargin: 2
            anchors.top: parent.top
            anchors.bottom: parent.bottom
            anchors.topMargin: menuPage.topPadding
            anchors.bottomMargin: menuPage.bottomPadding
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

        ColumnLayout {
            id: menuContent
            width: list.width
            spacing: IslandTheme.spaceXs

            MenuRow {
                objectName: "menu-usage"
                text: qsTr("Usage")
                symbol: "usage"
                onClicked: menuPage.dispatchRequested("navigation_selected", JSON.stringify({ navigation: "usage" }))
            }

            MenuRow {
                objectName: "menu-statistics"
                text: qsTr("Statistics")
                symbol: "stats"
                onClicked: menuPage.dispatchRequested("navigation_selected", JSON.stringify({ navigation: "statistics" }))
            }

            Rule {}

            PickerRow {
                id: screenSelector
                objectName: "menu-screen"
                label: qsTr("Screen")
                symbol: "screen"
                model: menuPage.screens
                selectedId: menuPage.optionalText(menuPage.windowState.selected_screen_id)
                onPicked: id => menuPage.dispatchRequested("screen_selected", JSON.stringify({ "id": id }))
            }

            PickerRow {
                id: soundSelector
                objectName: "menu-sound"
                label: menuPage.width < 356 ? qsTr("Sound") : qsTr("Notification Sound")
                symbol: "sound"
                model: menuPage.sounds
                selectedId: menuPage.optionalText(menuPage.settings.sound_id)
                previewable: true
                onPicked: id => menuPage.dispatchRequested("sound_selected", JSON.stringify({ "id": id }))
                onPreviewRequested: {
                    const id = menuPage.optionId(menuPage.sounds[currentIndex], currentIndex)
                    if (id.length > 0)
                        menuPage.dispatchRequested("sound_preview_requested", JSON.stringify({ "id": id }))
                }
            }

            MenuRow {
                objectName: "menu-anonymize"
                symbol: "privacy"
                text: qsTr("Email anonymous")
                Accessible.name: qsTr("Anonymize account email")
                toggle: true
                isOn: menuPage.settings.email_anonymous === true
                enabled: !menuPage.isOperationBusy("settings")
                onClicked: menuPage.dispatchRequested("email_anonymous_changed", JSON.stringify({ enabled: !isOn }))
            }

            MenuRow {
                objectName: "menu-fable"
                symbol: "calendar"
                text: qsTr("Show Fable weekly (7d)")
                toggle: true
                isOn: menuPage.settings.show_fable_weekly === true
                enabled: !menuPage.isOperationBusy("settings")
                onClicked: menuPage.dispatchRequested("show_fable_changed", JSON.stringify({ enabled: !isOn }))
            }

            MenuRow {
                objectName: "menu-token-expiry"
                symbol: "key"
                text: qsTr("Show token expiry")
                toggle: true
                isOn: menuPage.showTokenExpiry
                onClicked: menuPage.tokenExpiryRequested(!isOn)
            }

            MenuRow {
                id: connectionDisclosure
                objectName: "menu-connection-disclosure"
                symbol: "network"
                text: qsTr("llmux connection")
                mono: true
                value: menuPage.width < 280 ? "" : menuPage.displayText(menuPage.connection.endpoint_display).replace(/^https?:\/\//, "")
                disclosure: true
                expanded: menuPage.connectionExpanded
                onClicked: menuPage.connectionExpanded = !menuPage.connectionExpanded
            }

            IslandInlineMessage {
                objectName: "menu-connection-attention"
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                visible: menuPage.connectionNeedsAttention()
                type: menuPage.uiState.lifecycle === "fatal" || menuPage.hasValue(menuPage.connection.error)
                    ? Kirigami.MessageType.Error : Kirigami.MessageType.Warning
                text: menuPage.connectionAttentionText()
            }

            Disclosure {
                id: connectionCard
                objectName: "connection-settings"
                visible: menuPage.connectionExpanded
                contentItem: ColumnLayout {
                    spacing: IslandTheme.spaceSm
                    GridLayout {
                        Layout.fillWidth: true
                        columns: 2
                        columnSpacing: IslandTheme.formColumnGap
                        rowSpacing: IslandTheme.spaceSm

                        IslandFieldLabel { text: qsTr("Protocol") }
                        IslandComboBox {
                            id: connectionSchemeSelector
                            objectName: "connection-scheme-selector"
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            model: ["http", "https"]
                            Accessible.name: qsTr("Connection protocol")
                            currentIndex: menuPage.connectionSchemeDraft === "https" ? 1 : 0
                            enabled: !menuPage.isOperationBusy("settings")
                            onActivated: function(index) {
                                menuPage.connectionSchemeDraft = model[index]
                                menuPage.connectionValidationMessage = ""
                            }
                        }

                        IslandFieldLabel { text: qsTr("Host") }
                        IslandTextField {
                            id: connectionHostField
                            objectName: "connection-host"
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            text: menuPage.endpointHost(menuPage.connection.endpoint_display)
                            placeholderText: "127.0.0.1"
                            Accessible.name: qsTr("Host")
                            font.family: IslandTheme.monoFamily
                            enabled: !menuPage.isOperationBusy("settings")
                            inputMethodHints: Qt.ImhNoPredictiveText
                            onTextEdited: menuPage.connectionValidationMessage = ""
                        }

                        IslandFieldLabel { text: qsTr("Port") }
                        IslandTextField {
                            id: connectionPortField
                            objectName: "connection-port"
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            text: menuPage.endpointPort(menuPage.connection.endpoint_display)
                            placeholderText: "3456"
                            Accessible.name: qsTr("Port")
                            validator: IntValidator { bottom: 1; top: 65535 }
                            inputMethodHints: Qt.ImhDigitsOnly
                            font.family: IslandTheme.monoFamily
                            enabled: !menuPage.isOperationBusy("settings")
                            onTextEdited: menuPage.connectionValidationMessage = ""
                        }

                        IslandFieldLabel { text: qsTr("API key") }
                        IslandTextField {
                            id: connectionApiKeyField
                            objectName: "connection-key"
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            placeholderText: menuPage.settings.api_key_configured
                                ? qsTr("Leave blank to keep the stored key")
                                : qsTr("Required for a remote daemon")
                            Accessible.name: qsTr("API key")
                            echoMode: TextInput.Password
                            passwordCharacter: "●"
                            inputMethodHints: Qt.ImhSensitiveData | Qt.ImhNoPredictiveText
                            enabled: !menuPage.isOperationBusy("settings") && !menuPage.clearApiKeyRequested
                            onTextEdited: menuPage.connectionValidationMessage = ""
                            onAccepted: menuPage.applyConnectionDraft()
                        }

                        IslandFieldLabel {
                            text: qsTr("Stored key")
                            visible: menuPage.settings.api_key_configured === true
                        }

                        IslandCheckBox {
                            objectName: "connection-clear"
                            Layout.fillWidth: true
                            text: qsTr("Clear the stored API key")
                            visible: menuPage.settings.api_key_configured === true
                            enabled: !menuPage.isOperationBusy("settings")
                            checked: menuPage.clearApiKeyRequested
                            onToggled: {
                                menuPage.clearApiKeyRequested = checked
                                if (checked)
                                    connectionApiKeyField.text = ""
                                menuPage.connectionValidationMessage = ""
                            }
                        }
                    }

                    IslandInlineMessage {
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                        visible: menuPage.connectionValidationMessage.length > 0
                        type: Kirigami.MessageType.Error
                        text: menuPage.connectionValidationMessage
                    }
                    IslandButton {
                        objectName: "connection-apply"
                        Layout.fillWidth: true
                        text: qsTr("Apply & reconnect")
                        enabled: !menuPage.isOperationBusy("settings")
                        onClicked: menuPage.applyConnectionDraft()
                    }
                }
            }

            Rule {}

            MenuRow {
                objectName: "menu-update"
                text: qsTr("Update now")
                symbol: "update"
                value: menuPage.isOperationBusy("maintenance") ? qsTr("Updating…")
                    : menuPage.maintenance.update_available === true ? qsTr("Available") : ""
                enabled: !menuPage.isOperationBusy("maintenance")
                onClicked: menuPage.dispatchRequested("update_requested", "{}")
            }

            ColumnLayout {
                objectName: "maintenance-settings"
                Layout.fillWidth: true
                Layout.leftMargin: IslandTheme.pagePadding
                Layout.rightMargin: IslandTheme.pagePadding
                Layout.topMargin: IslandTheme.spaceXs
                Layout.bottomMargin: IslandTheme.spaceXs
                spacing: 6

                RowLayout {
                    spacing: 10
                    IslandIcon {
                        name: "package"
                        Layout.preferredWidth: 16
                        weight: 1.35
                    }
                    MenuLabel {
                        text: qsTr("Release channel")
                        font.pixelSize: 13
                        font.weight: Font.DemiBold
                        color: IslandTheme.secondaryText
                    }
                }
                IslandSegmentedControl {
                    id: channelSelector
                    objectName: "channel-selector"
                    Accessible.name: qsTr("Release channel")
                    Layout.preferredWidth: 142
                    Layout.maximumWidth: menuContent.width - 2 * IslandTheme.pagePadding
                    model: [qsTr("Stable"), qsTr("Preview")]
                    currentIndex: menuPage.currentChannel === "stable" ? 0
                        : menuPage.currentChannel === "preview" ? 1 : -1
                    enabled: currentIndex >= 0 && !menuPage.isOperationBusy("maintenance")
                    onActivated: function(index) {
                        const selected = index === 1 ? "preview" : "stable"
                        if (selected !== menuPage.currentChannel) {
                            menuPage.pendingChannel = selected
                            channelChangeConfirmation.open()
                        }
                    }
                }
                IslandInlineMessage {
                    Layout.fillWidth: true
                    Layout.minimumWidth: 0
                    visible: menuPage.hasValue(menuPage.maintenance.instructions)
                    text: menuPage.optionalText(menuPage.maintenance.instructions)
                }
            }

            MenuRow {
                objectName: "menu-event-disclosure"
                text: qsTr("Events")
                symbol: "events"
                value: menuPage.events.length > 0 ? String(menuPage.events.length) : ""
                disclosure: true
                expanded: menuPage.eventsExpanded
                onClicked: menuPage.eventsExpanded = !menuPage.eventsExpanded
            }
            Disclosure {
                objectName: "events-settings"
                visible: menuPage.eventsExpanded
                contentItem: ColumnLayout {
                    spacing: IslandTheme.spaceSm
                    Repeater {
                        model: menuPage.events
                        delegate: ColumnLayout {
                            id: eventCard
                            required property var modelData
                            readonly property var event: menuPage.objectOrEmpty(modelData)
                            Layout.fillWidth: true
                            spacing: IslandTheme.spaceXs

                            RowLayout {
                                objectName: "event-card-actions"
                                spacing: IslandTheme.spaceSm
                                Layout.fillWidth: true
                                MenuLabel {
                                    Layout.fillWidth: true
                                    Layout.minimumWidth: 0
                                    text: menuPage.displayText(eventCard.event.id)
                                }
                                IslandButton {
                                    text: qsTr("Edit")
                                    icon.name: "edit"
                                    enabled: !menuPage.isOperationBusy("event")
                                    onClicked: eventEditor.openForEdit(eventCard.event)
                                }
                                IslandButton {
                                    objectName: "request-event-removal"
                                    text: qsTr("Remove")
                                    display: AbstractButton.IconOnly
                                    icon.name: "trash"
                                    destructive: true
                                    Accessible.name: qsTr("Remove event")
                                    enabled: menuPage.hasValue(eventCard.event.id)
                                        && !menuPage.isOperationBusy("event")
                                    onClicked: {
                                        menuPage.pendingEvent = eventCard.event
                                        eventRemoveConfirmation.open()
                                    }
                                }
                            }
                            DetailValue {
                                text: qsTr("%1 → %2").arg(menuPage.displayText(eventCard.event.from))
                                    .arg(menuPage.displayText(eventCard.event.to))
                                color: IslandTheme.tertiaryText
                                font.family: IslandTheme.monoFamily
                                font.pixelSize: 10
                            }
                            DetailValue {
                                text: menuPage.displayText(eventCard.event.content)
                            }
                            IslandSeparator { Layout.fillWidth: true }
                        }
                    }
                    RowLayout {
                        Layout.fillWidth: true
                        DetailValue {
                            visible: menuPage.events.length === 0
                            text: qsTr("No configured events")
                        }
                        IslandButton {
                            objectName: "menu-add-event"
                            text: qsTr("Add event")
                            icon.name: "plus"
                            enabled: !menuPage.isOperationBusy("event")
                            onClicked: eventEditor.openForCreate()
                        }
                    }
                }
            }

            Rule {}

            MenuRow {
                objectName: "desktop-capabilities"
                text: qsTr("Launch at Login")
                Accessible.name: qsTr("Launch Islands at login")
                symbol: "power"
                toggle: menuPage.hasOwn(menuPage.autostart, "enabled")
                value: toggle ? "" : menuPage.unavailableText
                isOn: menuPage.autostart.enabled === true
                enabled: toggle && menuPage.autostart.available !== false
                    && !menuPage.isOperationBusy("autostart")
                onClicked: menuPage.dispatchRequested("autostart_changed", JSON.stringify({ enabled: !isOn }))
            }

            MenuRow {
                objectName: "menu-advanced-disclosure"
                text: qsTr("Advanced")
                symbol: "sliders"
                disclosure: true
                expanded: menuPage.advancedVisible
                onClicked: menuPage.advancedVisible = !menuPage.advancedVisible
            }

            Disclosure {
                objectName: "platform-diagnostics"
                visible: menuPage.advancedVisible
                contentItem: ColumnLayout {
                    spacing: IslandTheme.spaceSm
                    RowLayout {
                        Layout.fillWidth: true
                        MenuLabel {
                            text: qsTr("Desktop")
                            Layout.fillWidth: true
                        }
                        IslandButton {
                            text: qsTr("Test notification")
                            icon.name: "notifications"
                            onClicked: menuPage.dispatchRequested("test_notification", "{}")
                        }
                    }
                    GridLayout {
                        Layout.fillWidth: true
                        columns: 2
                        columnSpacing: IslandTheme.formColumnGap
                        rowSpacing: IslandTheme.spaceXs
                        IslandFieldLabel { text: qsTr("Surface") }
                        DetailValue { text: menuPage.surfaceModeText() }
                        IslandFieldLabel { text: qsTr("Layer shell") }
                        DetailValue { text: menuPage.capabilityExplanation("layer_shell") }
                        IslandFieldLabel { text: qsTr("System tray") }
                        DetailValue { text: menuPage.capabilityExplanation("tray") }
                        IslandFieldLabel { text: qsTr("Notifications") }
                        DetailValue { text: menuPage.capabilityExplanation("notifications") }
                        IslandFieldLabel { text: qsTr("Accessibility") }
                        DetailValue {
                            objectName: "accessibility-capability"
                            text: qsTr("Not required on Plasma; no global pointer monitoring")
                        }
                    }
                }
            }

            IslandInlineMessage {
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                visible: menuPage.optionalText(menuPage.operation.id).length > 0
                text: qsTr("Working on %1%2 · started %3")
                    .arg(menuPage.displayText(menuPage.operation.kind))
                    .arg(menuPage.hasValue(menuPage.operation.target_display)
                        ? qsTr(" for %1").arg(menuPage.operation.target_display) : "")
                    .arg(menuPage.formatTimestamp(menuPage.operation.started_at_ms))
            }

            Disclosure {
                objectName: "menu-verification-receipts"
                visible: menuPage.advancedVisible || menuPage.visibleMenuReceiptItems.length > 0
                contentItem: ColumnLayout {
                    spacing: IslandTheme.spaceSm
                    MenuLabel { text: qsTr("Verification receipts") }
                    DetailValue {
                        visible: menuPage.visibleMenuReceiptItems.length === 0
                        text: qsTr("No recent changes")
                    }
                    Repeater {
                        model: menuPage.visibleMenuReceiptItems
                        delegate: RowLayout {
                            id: receiptRow
                            required property var modelData
                            readonly property var receipt: menuPage.objectOrEmpty(modelData)
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            spacing: IslandTheme.spaceSm
                            Rectangle {
                                radius: width / 2
                                implicitWidth: IslandTheme.statusDot
                                implicitHeight: implicitWidth
                                color: menuPage.receiptOutcomeColor(receiptRow.receipt.outcome)
                            }
                            ColumnLayout {
                                Layout.fillWidth: true
                                Layout.minimumWidth: 0
                                spacing: 2
                                MenuLabel {
                                    Layout.fillWidth: true
                                    Layout.minimumWidth: 0
                                    text: qsTr("%1 · %2%3")
                                        .arg(menuPage.displayText(receiptRow.receipt.operation))
                                        .arg(menuPage.displayText(receiptRow.receipt.outcome))
                                        .arg(menuPage.hasValue(receiptRow.receipt.target_display)
                                            ? qsTr(" · %1").arg(receiptRow.receipt.target_display) : "")
                                    font.weight: Font.DemiBold
                                }
                                DetailValue { text: menuPage.displayText(receiptRow.receipt.message) }
                                DetailValue {
                                    text: qsTr("Started %1 · finished %2")
                                        .arg(menuPage.formatTimestamp(receiptRow.receipt.started_at_ms))
                                        .arg(menuPage.formatTimestamp(receiptRow.receipt.finished_at_ms))
                                    color: IslandTheme.tertiaryText
                                    font.pixelSize: 10
                                }
                            }
                        }
                    }
                }
            }

            Rule {}

            MenuRow {
                objectName: "open-releases"
                text: menuPage.aboutIslandsVersion.length > 0
                    ? qsTr("llmux-islands v%1").arg(menuPage.aboutIslandsVersion) : qsTr("llmux-islands")
                Accessible.description: qsTr("Releases")
                symbol: "info"
                enabled: menuPage.aboutReleasesUrl.length > 0
                onClicked: menuPage.dispatchRequested(
                    "open_url_requested", JSON.stringify({ "url": menuPage.aboutReleasesUrl }))
            }

            Disclosure {
                objectName: "about-llmux-islands"
                visible: menuPage.advancedVisible
                contentItem: GridLayout {
                    columns: 2
                    columnSpacing: IslandTheme.formColumnGap
                    rowSpacing: 2
                    IslandFieldLabel { text: qsTr("Islands version") }
                    DetailValue {
                        objectName: "about-islands-version"
                        text: menuPage.displayText(menuPage.aboutIslandsVersion)
                    }
                    IslandFieldLabel { text: qsTr("Daemon version") }
                    DetailValue {
                        objectName: "about-daemon-version"
                        text: menuPage.displayText(menuPage.aboutDaemonVersion)
                    }
                    IslandFieldLabel { text: qsTr("Latest version") }
                    DetailValue { text: menuPage.displayText(menuPage.maintenance.latest_version) }
                    IslandFieldLabel { text: qsTr("Install owner") }
                    DetailValue { text: menuPage.displayText(menuPage.maintenance.install_owner) }
                    IslandFieldLabel { text: qsTr("New release") }
                    DetailValue {
                        text: typeof menuPage.maintenance.update_available === "boolean"
                            ? (menuPage.maintenance.update_available ? qsTr("Yes") : qsTr("No"))
                            : menuPage.unavailableText
                    }
                    IslandFieldLabel { text: qsTr("License") }
                    DetailValue {
                        objectName: "about-license"
                        text: menuPage.displayText(menuPage.aboutLicense)
                    }
                    IslandFieldLabel { text: qsTr("Font license") }
                    IslandButton {
                        Layout.alignment: Qt.AlignLeft
                        Layout.maximumWidth: Math.max(72, menuPage.width - 180)
                        text: qsTr("Inter · SIL OFL 1.1")
                        icon.name: "external"
                        Accessible.name: qsTr("Open the Inter font license")
                        onClicked: menuPage.dispatchRequested("open_url_requested",
                            JSON.stringify({ "url": "https://github.com/google/fonts/blob/main/ofl/inter/OFL.txt" }))
                    }
                    IslandFieldLabel { text: qsTr("Source") }
                    DetailValue {
                        objectName: "about-source-url"
                        text: menuPage.displayText(menuPage.aboutSourceUrl)
                    }
                }
            }

            MenuRow {
                objectName: "menu-github"
                text: qsTr("llmux on GitHub")
                symbol: "star"
                enabled: menuPage.hasValue(menuPage.aboutSourceUrl)
                onClicked: menuPage.dispatchRequested(
                    "open_url_requested", JSON.stringify({ "url": menuPage.aboutSourceUrl }))
            }

            Rule {}

            MenuRow {
                objectName: "menu-quit"
                text: qsTr("Quit")
                symbol: "quit"
                destructive: true
                onClicked: menuPage.dispatchRequested("quit_requested", "{}")
            }
        }
    }

    IslandDialog {
        id: eventEditor
        objectName: "event-editor"
        parent: Overlay.overlay
        anchors.centerIn: parent
        width: Math.min(440, parent ? parent.width - 32 : 440)
        modal: true
        focus: true
        closePolicy: Popup.CloseOnEscape
        title: editingExisting ? qsTr("Edit event") : qsTr("Create event")

        property bool editingExisting: false
        property string originalId: ""
        property string validationMessage: ""

        function openForCreate() {
            editingExisting = false
            originalId = ""
            eventIdField.text = ""
            eventFromField.text = ""
            eventToField.text = ""
            eventContentField.text = ""
            validationMessage = ""
            open()
            eventIdField.forceActiveFocus()
        }

        function openForEdit(event) {
            var draft = menuPage.objectOrEmpty(event)
            editingExisting = true
            originalId = menuPage.optionalText(draft.id)
            eventIdField.text = menuPage.optionalText(draft.id)
            eventFromField.text = menuPage.optionalText(draft.from)
            eventToField.text = menuPage.optionalText(draft.to)
            eventContentField.text = menuPage.optionalText(draft.content)
            validationMessage = ""
            open()
            eventFromField.forceActiveFocus()
        }

        function submit() {
            validationMessage = menuPage.validateEventDraft(
                eventIdField.text,
                eventFromField.text,
                eventToField.text,
                eventContentField.text
            )
            if (validationMessage.length > 0)
                return
            menuPage.dispatchRequested(
                "event_upsert_requested",
                JSON.stringify({
                    "event": {
                        "id": eventIdField.text.trim(),
                        "from": eventFromField.text.trim(),
                        "to": eventToField.text.trim(),
                        "content": eventContentField.text.trim()
                    }
                })
            )
            close()
        }

        contentItem: ColumnLayout {
            spacing: IslandTheme.spaceSm

            IslandTextField {
                id: eventIdField
                objectName: "event-id"
                Layout.fillWidth: true
                placeholderText: qsTr("Event ID")
                readOnly: eventEditor.editingExisting && eventEditor.originalId.length > 0
                onTextEdited: eventEditor.validationMessage = ""
            }
            IslandTextField {
                id: eventFromField
                objectName: "event-from"
                Layout.fillWidth: true
                placeholderText: qsTr("From · YYYYMMDDHHMM or RFC 3339")
                inputMethodHints: Qt.ImhNoPredictiveText
                onTextEdited: eventEditor.validationMessage = ""
            }
            IslandTextField {
                id: eventToField
                objectName: "event-to"
                Layout.fillWidth: true
                placeholderText: qsTr("To · YYYYMMDDHHMM or RFC 3339")
                inputMethodHints: Qt.ImhNoPredictiveText
                onTextEdited: eventEditor.validationMessage = ""
            }
            IslandTextArea {
                id: eventContentField
                objectName: "event-content"
                Layout.fillWidth: true
                Layout.preferredHeight: Kirigami.Units.gridUnit * 5
                placeholderText: qsTr("Event content")
                wrapMode: TextEdit.Wrap
                onTextChanged: eventEditor.validationMessage = ""
            }
            IslandInlineMessage {
                Layout.fillWidth: true
                visible: eventEditor.validationMessage.length > 0
                type: Kirigami.MessageType.Error
                text: eventEditor.validationMessage
            }
            RowLayout {
                objectName: "event-dialog-actions"
                spacing: IslandTheme.spaceSm
                Layout.fillWidth: true
                Item { Layout.fillWidth: true }
                IslandButton {
                    text: qsTr("Cancel")
                    onClicked: eventEditor.close()
                }
                IslandButton {
                    text: eventEditor.editingExisting ? qsTr("Save") : qsTr("Create")
                    highlighted: true
                    objectName: "event-save"
                    onClicked: eventEditor.submit()
                }
            }
        }
    }

    IslandDialog {
        id: eventRemoveConfirmation
        objectName: "event-remove-confirmation"
        parent: Overlay.overlay
        anchors.centerIn: parent
        modal: true
        focus: true
        width: Math.min(360, parent ? parent.width - 32 : 360)
        title: qsTr("Remove event?")
        standardButtons: Dialog.Yes | Dialog.Cancel
        contentItem: ColumnLayout {
            DetailValue {
                text: qsTr("Remove %1? This changes the daemon configuration.")
                    .arg(menuPage.displayText(menuPage.pendingEvent.id))
            }
        }
        onAccepted: {
            var id = menuPage.optionalText(menuPage.pendingEvent.id)
            if (id.length > 0)
                menuPage.dispatchRequested(
                    "event_remove_requested",
                    JSON.stringify({ "id": id })
                )
            menuPage.pendingEvent = ({})
        }
        onRejected: menuPage.pendingEvent = ({})
    }

    IslandDialog {
        id: channelChangeConfirmation
        objectName: "channel-change-confirmation"
        parent: Overlay.overlay
        anchors.centerIn: parent
        modal: true
        focus: true
        width: Math.min(360, parent ? parent.width - 32 : 360)
        title: qsTr("Change release channel?")
        standardButtons: Dialog.Yes | Dialog.Cancel
        contentItem: ColumnLayout {
            DetailValue {
                text: qsTr("Switch llmux and Islands from %1 to %2? Reopen the app when the change is complete.")
                    .arg(menuPage.displayText(menuPage.currentChannel))
                    .arg(menuPage.displayText(menuPage.pendingChannel))
            }
        }
        onAccepted: {
            if (menuPage.pendingChannel === "stable"
                    || menuPage.pendingChannel === "preview")
                menuPage.dispatchRequested(
                    "channel_change_requested",
                    JSON.stringify({ "channel": menuPage.pendingChannel })
                )
            menuPage.pendingChannel = ""
        }
        onRejected: menuPage.pendingChannel = ""
    }
}
