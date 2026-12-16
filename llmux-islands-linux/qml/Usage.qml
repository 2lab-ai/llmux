pragma ComponentBehavior: Bound

import QtQml
import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Basic as Basic
import QtQuick.Layouts

Basic.Page {
    id: usagePage
    padding: 0
    palette.window: IslandTheme.panel
    palette.windowText: IslandTheme.primaryText
    palette.text: IslandTheme.primaryText
    palette.buttonText: IslandTheme.primaryText
    palette.base: IslandTheme.field
    palette.highlight: IslandTheme.blue
    palette.highlightedText: IslandTheme.primaryText
    background: Rectangle { color: IslandTheme.panel }

    property var uiState: ({})
    property var codingController: null
    property var triageHost: null
    property bool snapshotMode: false
    property bool showTokenExpiry: false
    property bool advancedVisible: false
    property bool adding: false
    property string actionAccountId: ""
    property bool actionAnonymous: false
    property string dismissedLogin: ""
    property string dismissedReceipt: ""
    property var sessionTriage: ({})
    property alias snapshotReceiptTarget: verificationReceiptSection
    readonly property bool choosingFolder: coding.choosingFolder
    readonly property bool blocksIslandClose: choosingFolder || adding || loginActive
        || removeDialog.visible || accountMenu.visible || poolMenu.visible || untilResetMenu.visible
    readonly property bool reducedMotion: snapshotMode || IslandTheme.motion(usagePage, 1) === 0
    readonly property var usage: objectOrEmpty(uiState.usage)
    readonly property var settings: objectOrEmpty(uiState.settings)
    readonly property var connection: objectOrEmpty(uiState.connection)
    readonly property var accounts: arrayOrEmpty(usage.accounts)
    readonly property var currentByGroup: objectOrEmpty(usage.current_by_group)
    readonly property var providerInFlight: objectOrEmpty(usage.provider_in_flight)
    readonly property var login: objectOrEmpty(usage.login)
    readonly property var poolKeys: arrayOrEmpty(usage.keys)
    readonly property var verificationReceipts: usageReceipts(uiState.verification_receipts)
    readonly property string unavailableText: qsTr("Unavailable")
    readonly property bool isOffline: uiState.lifecycle === "offline" || uiState.lifecycle === "fatal"
    readonly property bool isStarting: uiState.lifecycle === "starting"
    readonly property bool online: uiState.lifecycle === "ready"
    readonly property bool loginCancelling: login.phase === "cancelling"
    readonly property bool loginActive: login.phase === "starting" || login.phase === "pending" || loginCancelling
    readonly property bool showLogin: loginActive || (loginIsTerminal() && dismissedLogin !== login.phase)
    readonly property bool workspaceVisible: online && accounts.length > 0 && !adding && !showLogin
    readonly property real preferredContentHeight: header.height + 10 + usageContent.implicitHeight
    readonly property double lastPoll: Number(connection.last_success_ms)
    property double liveNow: Date.now()
    readonly property double clockMs: snapshotMode && isFinite(lastPoll) ? lastPoll : liveNow
    readonly property var triage: triageHost ? triageHost.usageTriage : sessionTriage
    readonly property var attention: attentionRows(accounts)
    readonly property bool anonymous: settings.email_anonymous === true
    readonly property var selectedAccount: actionAccountId && anonymous === actionAnonymous
        ? accounts.find(a => a.id === actionAccountId) || ({}) : ({})
    readonly property bool actionEnabled: online && hasValue(selectedAccount.id)
                                          && !hasValue(selectedAccount.busy_action)
    onAnonymousChanged: {
        // A raw account name can collide with a different account's opaque
        // handle. Switching namespaces always requires an explicit reselection.
        if (actionAccountId) {
            actionAccountId = ""
            accountMenu.dismiss()
            if (removeDialog.visible)
                removeDialog.reject()
        }
    }
    signal dispatchRequested(string action, string payloadJson)

    Timer {
        interval: 1000
        repeat: true
        running: !usagePage.snapshotMode && usagePage.visible && usagePage.online
            && usagePage.Window.window?.semanticOpen !== false
        triggeredOnStart: true
        onTriggered: usagePage.liveNow = Date.now()
    }

    function refresh() {
        dispatchRequested("refresh_requested", JSON.stringify({ "source": "manual" }))
        spin.restart()
    }

    function accountMenuAt(account, anchor, x, y) {
        if (!online || !hasValue(account.id) || hasValue(account.busy_action))
            return
        actionAnonymous = anonymous
        actionAccountId = account.id
        const position = anchor.mapToItem(usagePage, x, y)
        accountMenu.popup(usagePage, position.x, position.y)
    }

    function toggleAdding() {
        adding = !adding
        accountNameField.clear()
        apiKeyField.clear()
        providerSelector.currentIndex = 0
        dismissedLogin = login.phase || ""
        scroller.contentY = 0
    }

    function providerMark(value) {
        switch (value) {
        case "claude": return "qrc:/providers/claude.svg"
        case "codex": return "qrc:/providers/codex.svg"
        case "gemini": return "qrc:/providers/gemini.png"
        default: return ""
        }
    }

    function planName(account) {
        const raw = account.plan_label
        if (!hasValue(raw))
            return ""
        const word = String(raw).toLowerCase()
        return word === "promax" ? "ProMax" : word[0].toUpperCase() + word.slice(1)
    }

    function namedGauge(account, kind) {
        return visibleGauges(account).find(gauge => gauge.kind === kind) || ({})
    }

    // Dismissal keys are independent of the changing percentage and countdown.
    // Account handles can be opaque, and are never rendered as email labels.
    function attentionRows(list) {
        const result = []
        for (const account of list) {
            const status = account.status
            const weekly = namedGauge(account, "seven_day")
            const fraction = weekly.remaining_fraction
            let rank = 0, kind = "", reason = "", detail = ""
            if (status === "auth_failed" || objectOrEmpty(account.token_expiry).state === "expired") {
                kind = "auth"
                reason = qsTr("authentication required — re-login")
            } else if (["active", "ok", "ready"].includes(status) && !account.paused
                       && weekly.available && typeof fraction === "number" && fraction <= 0.10) {
                const exhausted = weekly.used_fraction >= 0.995
                rank = exhausted ? 1 : 2
                kind = exhausted ? "limit:7d" : "low:7d"
                reason = exhausted ? qsTr("7d limit exhausted")
                    : qsTr("7d %1% left").arg(Math.round(fraction * 100))
                if (!weekly.resets_at)
                    detail = exhausted ? qsTr("reset unknown — rotate accounts")
                                       : qsTr("reset unknown — plan a switch")
            } else if (status === "degraded") {
                rank = 3
                kind = "degraded"
                reason = qsTr("degraded")
                detail = qsTr("reported by daemon — check llmux logs")
            } else {
                continue
            }
            result.push({
                "key": Qt.md5(JSON.stringify([anonymous, account.id, kind])),
                "name": accountDisplay(account), "reason": reason, "detail": detail,
                "deadline": rank === 1 || rank === 2 ? weekly.resets_at : null,
                "rank": rank, "remaining": rank === 2 ? fraction : 0
            })
        }
        return result.sort((a, b) => a.rank - b.rank || a.remaining - b.remaining)
    }

    function attentionDetail(item) {
        if (!item.deadline)
            return item.detail
        const seconds = Math.max(0, Math.floor((item.deadline - clockMs) / 1000))
        const minutes = Math.floor(seconds / 60), hours = Math.floor(minutes / 60)
        const duration = seconds < 60 ? seconds + "s"
            : minutes < 60 ? minutes + "m"
            : hours < 48 ? hours + "h" + (minutes % 60 ? " " + minutes % 60 + "m" : "")
            : Math.floor(hours / 24) + "d " + hours % 24 + "h"
        return qsTr("resets in %1").arg(duration)
    }

    function saveTriage(value) {
        if (triageHost)
            triageHost.usageTriage = value
        else
            sessionTriage = value
    }

    function placeAttention(rows, placement) {
        if (!reducedMotion)
            triageMotion.restart()
        const next = Object.assign({}, triage)
        for (const item of rows)
            next[item.key] = { "placement": placement, "absent": 0 }
        saveTriage(next)
    }

    // Like macOS, wait for 90 successful polls without a condition before
    // showing it as new. A failed read or a view switch is not a recovery.
    function observeAttention() {
        if (!online || snapshotMode || !triage || !Object.keys(triage).length)
            return
        const next = Object.assign({}, triage)
        for (const key of Object.keys(triage)) {
            const last = triage[key]
            if (last.poll === lastPoll)
                continue
            const absent = attention.some(row => row.key === key) ? 0 : last.absent + 1
            if (absent >= 90)
                delete next[key]
            else
                next[key] = { "placement": last.placement, "absent": absent, "poll": lastPoll }
        }
        saveTriage(next)
    }

    onLastPollChanged: Qt.callLater(observeAttention)
    onLoginActiveChanged: if (loginActive) dismissedLogin = ""
    onOnlineChanged: if (!online && adding) toggleAdding()

    Timer { id: triageMotion; interval: 175 }

    component FullTextHint: Basic.ToolTip {
        id: hint
        delay: 350
        width: Math.min(360, usagePage.width - 10, label.implicitWidth + 20)
        padding: 8
        contentItem: Text {
            id: label
            text: hint.text
            textFormat: Text.PlainText
            font.family: IslandTheme.fontFamily
            font.pixelSize: 11
            wrapMode: Text.Wrap
            color: IslandTheme.primaryText
        }
        background: Rectangle {
            radius: 7
            color: IslandTheme.popover
            border.color: IslandTheme.borderStrong
        }
    }

    component NameLabel: Item {
        id: nameLabel
        required property string label
        property bool small: false
        readonly property bool masked: usagePage.settings.email_anonymous === true
        implicitHeight: small ? 14 : 18
        implicitWidth: nameText.implicitWidth
        Text {
            id: nameText
            anchors.fill: parent
            text: nameLabel.label
            textFormat: Text.PlainText
            font.family: nameLabel.small ? IslandTheme.fontFamily : IslandTheme.monoFamily
            font.weight: Font.DemiBold
            font.pixelSize: nameLabel.small ? 11 : text.length <= 16 ? 14
                : text.length <= 26 ? 13 : text.length <= 38 ? 12 : 11
            font.letterSpacing: -0.2
            fontSizeMode: Text.HorizontalFit
            minimumPixelSize: 10
            color: "#e9e9e9"
            elide: Text.ElideMiddle
            verticalAlignment: Text.AlignVCenter
        }
        HoverHandler { id: nameHover }
        FullTextHint {
            visible: !nameLabel.masked && nameText.truncated && nameHover.hovered
            text: nameLabel.masked ? "" : nameLabel.label
        }
        ShaderEffectSource {
            anchors.fill: parent
            sourceItem: nameLabel.masked ? nameText : null
            visible: nameLabel.masked
            hideSource: true
            smooth: false
            textureSize: Qt.size(Math.max(1, Math.floor(width / 4)), 4)
        }
    }

    component AttentionSection: Rectangle {
        id: attentionSection
        required property bool minimized
        readonly property bool stacked: width < 460
        readonly property var rows: usagePage.attention.filter(item => {
            const entry = usagePage.triage && usagePage.triage[item.key]
            return minimized ? entry && entry.placement === "bottom" : !entry
        })
        visible: rows.length > 0

        radius: 10
        color: "#101010"
        implicitHeight: 40 + (stacked ? 36 : 20) * rows.length
        Column {
            anchors.fill: parent
            anchors.margins: 10
            spacing: 6
            RowLayout {
                width: parent.width
                height: 20
                spacing: 6
                Text {
                    Layout.fillWidth: true
                    text: qsTr("NEEDS ATTENTION")
                    font.pixelSize: 10
                    font.weight: Font.Bold
                    color: "#ffb847"
                    font.family: IslandTheme.monoFamily
                }
                IslandButton {
                    visible: !attentionSection.minimized
                    Layout.preferredWidth: 20
                    Layout.preferredHeight: 20
                    icon.name: "minus"
                    icon.width: 11
                    display: AbstractButton.IconOnly
                    Accessible.name: qsTr("Move to the bottom")
                    ToolTip.visible: hovered
                    ToolTip.text: Accessible.name
                    onClicked: usagePage.placeAttention(attentionSection.rows, "bottom")
                }
                IslandButton {
                    Layout.preferredWidth: 20
                    Layout.preferredHeight: 20
                    icon.name: "close"
                    icon.width: 10
                    display: AbstractButton.IconOnly
                    Accessible.name: qsTr("Dismiss")
                    ToolTip.visible: hovered
                    ToolTip.text: Accessible.name
                    onClicked: usagePage.placeAttention(attentionSection.rows, "dismissed")
                }
            }
            Repeater {
                model: attentionSection.rows
                delegate: GridLayout {
                    id: notice
                    required property var modelData
                    width: parent.width
                    height: attentionSection.stacked ? 30 : 14
                    columns: attentionSection.stacked ? 2 : 3
                    columnSpacing: 8
                    rowSpacing: 2
                    NameLabel {
                        small: true
                        label: notice.modelData.name
                        Layout.row: 0
                        Layout.column: 0
                        Layout.fillWidth: attentionSection.stacked
                        Layout.maximumWidth: attentionSection.stacked ? notice.width : Math.min(190, notice.width * 0.32)
                        Layout.minimumWidth: 42
                    }
                    Text {
                        id: reason
                        Layout.row: attentionSection.stacked ? 1 : 0
                        Layout.column: attentionSection.stacked ? 0 : 1
                        Layout.columnSpan: attentionSection.stacked ? 2 : 1
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                        text: notice.modelData.reason
                        textFormat: Text.PlainText
                        color: "#c6c6c6"
                        font.family: IslandTheme.monoFamily
                        font.pixelSize: 11
                        elide: Text.ElideRight
                        HoverHandler { id: reasonHover }
                        FullTextHint {
                            visible: reason.truncated && reasonHover.hovered
                            text: reason.text
                        }
                    }
                    Text {
                        id: detail
                        Layout.row: 0
                        Layout.column: attentionSection.stacked ? 1 : 2
                        Layout.maximumWidth: notice.width * (attentionSection.stacked ? 0.55 : 0.39)
                        Layout.minimumWidth: 0
                        visible: text.length > 0
                        text: usagePage.attentionDetail(notice.modelData)
                        textFormat: Text.PlainText
                        color: "#909090"
                        font.family: IslandTheme.monoFamily
                        font.pixelSize: 10
                        elide: Text.ElideRight
                        HoverHandler { id: detailHover }
                        FullTextHint {
                            visible: detail.truncated && detailHover.hovered
                            text: detail.text
                        }
                    }
                }
            }
        }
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

    function clampFraction(value) {
        if (!hasValue(value))
            return 0
        var number = Number(value)
        if (!isFinite(number))
            return 0
        return Math.max(0, Math.min(1, number))
    }

    function optionalText(value) {
        return hasValue(value) ? String(value) : unavailableText
    }

    function optionalTime(value) {
        if (!hasValue(value))
            return unavailableText
        var milliseconds = Number(value)
        if (!isFinite(milliseconds) || milliseconds < 0)
            return unavailableText
        var date = new Date(milliseconds)
        return isNaN(date.getTime())
                ? unavailableText : Qt.formatDateTime(date, "yyyy-MM-dd hh:mm:ss")
    }

    function providerLabel(value) {
        switch (String(value).toLowerCase()) {
        case "claude": return qsTr("Claude")
        case "codex": return qsTr("Codex")
        case "grok": return qsTr("Grok")
        case "gemini": return qsTr("Gemini")
        case "api": return qsTr("API key")
        default: return qsTr("Unknown provider")
        }
    }

    function accountDisplay(account) {
        account = objectOrEmpty(account)
        return optionalText(account.display_name)
    }

    // Subscription pools (.prd/28): the pool id is posted back verbatim; a
    // tile without `pool` (older daemon) is global.
    function accountPool(account) {
        account = objectOrEmpty(account)
        return hasValue(account.pool) ? String(account.pool) : "shared"
    }

    // Global, then each live key by name; the current pool is checked. A pool
    // the menu cannot offer (a named pool, or a key no longer live) is listed
    // checked and disabled so the current choice stays visible.
    function poolChoices(account) {
        account = objectOrEmpty(account)
        var current = accountPool(account)
        var rows = [{
            "pool": "shared",
            "title": qsTr("Global"),
            "checked": current === "shared",
            "enabled": true
        }]
        var keyRows = untilResetChoices(account, false)
        var offered = current === "shared"
        for (var index = 0; index < keyRows.length; index += 1)
            offered = offered || keyRows[index].checked
        if (!offered) {
            rows.push({
                "pool": current,
                "title": hasValue(account.pool_label) ? String(account.pool_label) : current,
                "checked": true,
                "enabled": false
            })
        }
        return rows.concat(keyRows)
    }

    // One row per live key. With `untilReset`, the key the subscription is
    // lent to with an end time is checked; without it, the current key is.
    function untilResetChoices(account, untilReset) {
        account = objectOrEmpty(account)
        var current = accountPool(account)
        var lentWithEnd = hasValue(account.pool_until_ms)
        return poolKeys.map(function(keyValue) {
            var key = objectOrEmpty(keyValue)
            var pool = "key:" + String(key.id)
            return {
                "pool": pool,
                "title": optionalText(key.name),
                "checked": current === pool && (!untilReset || lentWithEnd),
                "enabled": true
            }
        })
    }

    // The card's pool line: empty while global, else the key or pool name and
    // the loan's local end time (dated when more than a day away).
    function poolSummary(account) {
        account = objectOrEmpty(account)
        var pool = accountPool(account)
        if (pool === "shared")
            return ""
        var name = hasValue(account.pool_label) ? String(account.pool_label) : pool
        if (!hasValue(account.pool_until_ms))
            return name
        var until = new Date(Number(account.pool_until_ms))
        if (isNaN(until.getTime()))
            return name
        var format = until.getTime() - clockMs > 24 * 3600 * 1000 ? "M/d hh:mm" : "hh:mm"
        return qsTr("%1 · until %2").arg(name).arg(Qt.formatDateTime(until, format))
    }

    function assignPool(account, pool, untilReset) {
        account = objectOrEmpty(account)
        if (!actionEnabled || account.id !== actionAccountId)
            return
        var payload = { "account": account.id, "pool": pool }
        if (untilReset)
            payload["until"] = "reset"
        dispatchRequested("assign_pool_requested", JSON.stringify(payload))
    }

    function accountIsCurrent(account) {
        account = objectOrEmpty(account)
        if (hasOwn(account, "current"))
            return account.current === true
        if (!hasValue(account.id))
            return false
        var groups = Object.keys(currentByGroup)
        for (var index = 0; index < groups.length; index += 1) {
            if (currentByGroup[groups[index]] === account.id)
                return true
        }
        return false
    }

    function providerCounters() {
        var rows = []
        var keys = Object.keys(providerInFlight).sort()
        for (var index = 0; index < keys.length; index += 1) {
            var count = Number(providerInFlight[keys[index]])
            if (isFinite(count) && count > 0) {
                rows.push({
                    "provider": keys[index],
                    "count": Math.floor(count)
                })
            }
        }
        return rows
    }

    function visibleGauges(account) {
        account = objectOrEmpty(account)
        var gauges = arrayOrEmpty(account.gauges)
        return gauges.filter(function(gaugeValue) {
            var gauge = objectOrEmpty(gaugeValue)
            return gauge.kind !== "fable_weekly"
                    || settings.show_fable_weekly !== false
        })
    }


    function renderedGaugeCount() {
        return tileRepeater.count
    }

    function renderedVerificationReceiptCount() {
        return verificationReceipts.length
    }

    function gaugeLabel(gauge) {
        gauge = objectOrEmpty(gauge)
        switch (gauge.kind) {
        case "seven_day": return qsTr("7 day")
        case "fable_weekly": return qsTr("Fable weekly")
        default: return qsTr("Quota")
        }
    }

    function gaugeUsed(gauge) {
        gauge = objectOrEmpty(gauge)
        if (gauge.available !== true || !hasValue(gauge.used_fraction))
            return unavailableText
        return qsTr("%1% used").arg(Math.round(clampFraction(gauge.used_fraction) * 100))
    }

    function gaugeReset(gauge) {
        gauge = objectOrEmpty(gauge)
        if (hasValue(gauge.reset_text))
            return String(gauge.reset_text)
        if (hasValue(gauge.resets_at))
            return qsTr("Resets %1").arg(optionalTime(gauge.resets_at))
        return unavailableText
    }

    function tokenExpirySummary(account) {
        var tokenExpiry = objectOrEmpty(objectOrEmpty(account).token_expiry)
        if (!hasValue(tokenExpiry.countdown_text))
            return unavailableText
        return hasValue(tokenExpiry.state)
                ? String(tokenExpiry.state) + " · " + String(tokenExpiry.countdown_text)
                : String(tokenExpiry.countdown_text)
    }

    function tokenExpiryDetails(account) {
        var tokenExpiry = objectOrEmpty(objectOrEmpty(account).token_expiry)
        return hasValue(tokenExpiry.expires_at_ms)
                ? qsTr("Expires %1").arg(optionalTime(tokenExpiry.expires_at_ms))
                : unavailableText
    }

    function warningMessage(account) {
        account = objectOrEmpty(account)
        if (hasValue(account.blocked_reason))
            return String(account.blocked_reason)
        var tokenExpiry = objectOrEmpty(account.token_expiry)
        if (tokenExpiry.state === "expired")
            return qsTr("Authentication required: this credential has expired")
        if (account.status === "auth_failed")
            return qsTr("Sign in again to reconnect this account.")
        if (account.status === "degraded")
            return qsTr("Degraded · check llmux logs")
        if (account.healthy === false && ["active", "ready", "ok"].includes(account.status))
            return qsTr("This account needs attention")
        if (hasValue(account.status))
            return String(account.status)
        return qsTr("This account needs attention")
    }

    function isHttpUrl(value) {
        if (!hasValue(value))
            return false
        var normalized = String(value).toLowerCase()
        return normalized.startsWith("https://") || normalized.startsWith("http://")
    }

    function loginIsTerminal() {
        return login.phase === "done" || login.phase === "error"
                || login.phase === "cancelled"
    }

    function loginMessage() {
        if (hasValue(login.message))
            return String(login.message)
        if (login.phase === "starting")
            return qsTr("Starting %1 login…").arg(providerLabel(login.provider))
        if (login.phase === "pending")
            return qsTr("Waiting for %1 sign-in approval…").arg(providerLabel(login.provider))
        if (login.phase === "done")
            return qsTr("Account added")
        if (login.phase === "error")
            return qsTr("Login failed")
        if (login.phase === "cancelled")
            return qsTr("Login cancelled")
        return ""
    }

    function usageReceipts(value) {
        var supported = {
            "login": true,
            "add_account": true,
            "pause_account": true,
            "assign_pool": true,
            "remove_account": true
        }
        return arrayOrEmpty(value).filter(function(receiptValue) {
            var receipt = objectOrEmpty(receiptValue)
            return supported[receipt.operation] === true
        }).slice(-6).reverse()
    }

    function visibleUsageReceipts() {
        if (advancedVisible)
            return verificationReceipts
        return verificationReceipts.filter(function(receiptValue) {
            return objectOrEmpty(receiptValue).outcome === "failed"
        })
    }

    function receiptOperation(receipt) {
        receipt = objectOrEmpty(receipt)
        switch (receipt.operation) {
        case "login": return qsTr("Login")
        case "add_account": return qsTr("Add account")
        case "pause_account": return qsTr("Pause or resume")
        case "assign_pool": return qsTr("Pool")
        case "remove_account": return qsTr("Remove account")
        default: return qsTr("Account operation")
        }
    }

    function receiptSummary(receipt) {
        receipt = objectOrEmpty(receipt)
        var parts = [receiptOperation(receipt), optionalText(receipt.outcome)]
        if (hasValue(receipt.target_display))
            parts.push(String(receipt.target_display))
        return parts.join(" · ")
    }

    function receiptTiming(receipt) {
        receipt = objectOrEmpty(receipt)
        var started = optionalTime(receipt.started_at_ms)
        var finished = optionalTime(receipt.finished_at_ms)
        return started === unavailableText && finished === unavailableText
                ? unavailableText : started + " → " + finished
    }

    GridLayout {
        id: header
        readonly property bool stacked: width < 360
        anchors.top: parent.top
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.leftMargin: 2
        anchors.rightMargin: 2
        columns: 5
        height: stacked ? 56 : 24
        rowSpacing: 8
        columnSpacing: 8
        Text {
            objectName: "workspace-title"
            Layout.row: 0
            Layout.column: 0
            Layout.minimumWidth: 0
            text: usagePage.accounts.length ? qsTr("Your AI workspace") : qsTr("Get started")
            color: "#f8f8f8"
            font.family: IslandTheme.fontFamily
            font.pixelSize: 15
            font.weight: IslandTheme.fontFamily === "Inter" ? Font.DemiBold : Font.Bold
            font.letterSpacing: -0.35
            minimumPixelSize: 11
            fontSizeMode: Text.HorizontalFit
            elide: Text.ElideRight
        }
        AbstractButton {
            id: advanced
            Layout.row: 0
            Layout.column: 1
            objectName: "usage-advanced-disclosure"
            text: qsTr("Advanced")
            checkable: true
            checked: usagePage.advancedVisible
            enabled: usagePage.workspaceVisible
            hoverEnabled: true
            implicitHeight: 24
            implicitWidth: countRow.implicitWidth
            Accessible.name: qsTr("Show advanced usage details")
            ToolTip.visible: hovered
            ToolTip.delay: 300
            ToolTip.text: checked ? qsTr("Hide account details") : qsTr("Show account details")
            onClicked: usagePage.advancedVisible = checked
            contentItem: Row {
                id: countRow
                spacing: 5
                Rectangle {
                    anchors.verticalCenter: parent.verticalCenter
                    width: 6
                    height: 6
                    radius: 3
                    color: usagePage.online ? IslandTheme.green : usagePage.isStarting
                        ? IslandTheme.tertiaryText : IslandTheme.red
                }
                Text {
                    anchors.verticalCenter: parent.verticalCenter
                    visible: usagePage.width >= 455 || (header.stacked && usagePage.width >= 276)
                    text: usagePage.isStarting ? qsTr("connecting…")
                        : !usagePage.online ? qsTr("offline")
                        : !usagePage.accounts.length ? qsTr("Connected")
                        : usagePage.accounts.length === 1 ? qsTr("1 account")
                        : qsTr("%1 accounts").arg(usagePage.accounts.length)
                    font.family: IslandTheme.monoFamily
                    font.pixelSize: 10
                    color: advanced.hovered || advanced.checked ? "#d2d2d2" : "#909090"
                }
                IslandIcon {
                    anchors.verticalCenter: parent.verticalCenter
                    size: 10
                    color: IslandTheme.secondaryText
                    opacity: advanced.checked || advanced.hovered || advanced.visualFocus ? 1 : 0
                    name: advanced.checked ? "chevron-up" : "chevron-down"
                }
            }
        }
        Item { Layout.row: 0; Layout.column: 2; Layout.fillWidth: true }
        IslandButton {
            objectName: "connect-account"
            Layout.row: header.stacked ? 1 : 0
            Layout.column: header.stacked ? 0 : 3
            Layout.columnSpan: header.stacked ? 5 : 1
            Layout.fillWidth: header.stacked
            Layout.preferredWidth: usagePage.adding ? 64 : Math.max(128, implicitWidth)
            Layout.preferredHeight: 24
            text: usagePage.adding ? qsTr("Done") : qsTr("Connect account")
            font.pixelSize: 13
            font.weight: Font.DemiBold
            font.letterSpacing: -0.25
            enabled: usagePage.online && !usagePage.loginActive
            onClicked: usagePage.toggleAdding()
        }
        IslandButton {
            id: refreshButton
            Layout.row: 0
            Layout.column: 4
            objectName: "refresh-accounts"
            Layout.preferredWidth: 24
            Layout.preferredHeight: 24
            display: AbstractButton.IconOnly
            icon.name: "refresh"
            icon.width: 12
            Accessible.name: qsTr("Refresh accounts")
            enabled: !usagePage.isStarting
            ToolTip.visible: hovered
            ToolTip.text: Accessible.name
            onClicked: usagePage.refresh()
            RotationAnimation on rotation {
                id: spin
                running: false
                from: 0
                to: 360
                duration: IslandTheme.motion(refreshButton, 330)
                easing.type: Easing.OutCubic
            }
        }
    }

    Flickable {
        id: scroller
        anchors.fill: parent
        anchors.topMargin: header.height + 10
        contentWidth: width
        contentHeight: usageContent.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        interactive: contentHeight > height
        ScrollBar.vertical: Basic.ScrollBar {
            policy: scroller.contentHeight > scroller.height ? ScrollBar.AsNeeded : ScrollBar.AlwaysOff
            width: 5
            hoverEnabled: true
        }

        Column {
            id: usageContent
            width: scroller.width
            spacing: 0
            // Animate the gap once after an explicit triage action. Routine
            // polls, window resizing, and reduced-motion mode stay immediate.
            move: Transition {
                enabled: triageMotion.running && !usagePage.reducedMotion
                NumberAnimation { property: "y"; duration: 135; easing.type: Easing.OutCubic }
            }
            add: Transition {
                enabled: triageMotion.running && !usagePage.reducedMotion
                NumberAnimation { property: "opacity"; from: 0; to: 1; duration: 120; easing.type: Easing.OutQuad }
            }

            Rectangle {
                id: onboarding
                objectName: usagePage.isOffline ? "usage-offline-state" : usagePage.isStarting
                    ? "usage-connecting-state" : "usage-empty-state"
                width: parent.width
                visible: !usagePage.adding && !usagePage.showLogin && !usagePage.workspaceVisible
                implicitHeight: setup.implicitHeight + 36
                radius: 16
                color: "#101010"
                ColumnLayout {
                    id: setup
                    x: 18
                    y: 18
                    width: parent.width - 36
                    spacing: 14
                    BusyIndicator {
                        visible: usagePage.isStarting
                        running: visible
                        Layout.alignment: Qt.AlignHCenter
                        Layout.preferredWidth: 24
                        Layout.preferredHeight: 24
                    }
                    Text {
                        Layout.fillWidth: true
                        text: usagePage.isStarting ? qsTr("Getting your workspace ready")
                            : usagePage.isOffline ? qsTr("Let’s reconnect llmux") : qsTr("One place for your AI accounts.")
                        wrapMode: Text.Wrap
                        color: "#fafafa"
                        font.family: IslandTheme.fontFamily
                        font.pixelSize: usagePage.online ? 22 : 17
                        font.weight: Font.DemiBold
                        horizontalAlignment: usagePage.online ? Text.AlignLeft : Text.AlignHCenter
                    }
                    Text {
                        Layout.fillWidth: true
                        textFormat: Text.PlainText
                        text: usagePage.isStarting ? qsTr("Connecting to llmux…")
                            : usagePage.isOffline ? usagePage.connection.error || qsTr("The daemon is unavailable.")
                            : qsTr("Connect an account you already use. Then choose a project and open Claude Code or Codex.")
                        wrapMode: Text.Wrap
                        horizontalAlignment: usagePage.online ? Text.AlignLeft : Text.AlignHCenter
                        color: IslandTheme.secondaryText
                        font.family: IslandTheme.fontFamily
                        font.pixelSize: 13
                    }
                    RowLayout {
                        visible: usagePage.isOffline
                        Layout.alignment: Qt.AlignHCenter
                        spacing: 8
                        IslandButton {
                            text: qsTr("Retry")
                            highlighted: true
                            onClicked: usagePage.refresh()
                        }
                        IslandButton {
                            text: qsTr("Connection settings")
                            onClicked: {
                                if (usagePage.triageHost)
                                    usagePage.triageHost.openConnectionSettings = true
                                usagePage.dispatchRequested("navigation_selected", JSON.stringify({ "navigation": "menu" }))
                            }
                        }
                        IslandButton {
                            visible: usagePage.width > 440
                            text: qsTr("Copy update command")
                            onClicked: usagePage.dispatchRequested("copy_text_requested", JSON.stringify({ "text": "llmux update" }))
                        }
                    }
                    Row {
                        visible: usagePage.online && usagePage.width > 390
                        spacing: 18
                        Repeater {
                            model: [qsTr("Connect account"), qsTr("Choose project"), qsTr("Start coding")]
                            delegate: Row {
                                id: step
                                required property int index
                                required property string modelData
                                spacing: 5
                                Rectangle {
                                    width: 15
                                    height: 15
                                    radius: 8
                                    color: step.index === 0 ? "#eaeaea" : "transparent"
                                    border.color: IslandTheme.secondaryText
                                    Text {
                                        anchors.centerIn: parent
                                        text: step.index + 1
                                        color: step.index === 0 ? "#111111" : "#dddddd"
                                        font.pixelSize: 10
                                    }
                                }
                                Text {
                                    text: step.modelData
                                    font.family: IslandTheme.fontFamily
                                    font.pixelSize: 11
                                    color: IslandTheme.secondaryText
                                }
                            }
                        }
                    }
                    IslandButton {
                        visible: usagePage.online
                        text: qsTr("Connect your first account")
                        accentColor: "#3b944d"
                        highlighted: true
                        onClicked: usagePage.toggleAdding()
                    }
                    Text {
                        Layout.fillWidth: true
                        visible: usagePage.online
                        text: qsTr("Add Claude, Codex, Grok, Gemini, or an Anthropic API key.")
                        color: IslandTheme.tertiaryText
                        font.family: IslandTheme.fontFamily
                        font.pixelSize: 11
                        wrapMode: Text.Wrap
                    }
                }
            }

            Rectangle {
                id: addPanel
                objectName: "add-account-panel"
                visible: usagePage.adding
                width: parent.width
                implicitHeight: addFields.implicitHeight + 24
                radius: 10
                color: "#101010"
                readonly property var providers: [
                    { "key": "claude", "label": qsTr("Claude"), "action": qsTr("Sign in to Claude"),
                      "description": qsTr("Sign in to your Claude account in your browser.") },
                    { "key": "codex", "label": qsTr("Codex"), "action": qsTr("Sign in to ChatGPT"),
                      "description": qsTr("Sign in to your ChatGPT account in your browser.") },
                    { "key": "grok", "label": qsTr("Grok"), "action": qsTr("Sign in to Grok"),
                      "description": qsTr("Sign in to Grok in your browser and approve the verification code.") },
                    { "key": "gemini", "label": qsTr("Gemini (Google)"), "action": qsTr("Sign in to Google (Gemini)"),
                      "description": qsTr("Sign in in your browser with the Google account that has Antigravity access. Google may suspend accounts that use Antigravity through third-party tools.") },
                    { "key": "api", "label": qsTr("API key"), "action": qsTr("Add API key"),
                      "description": qsTr("Add an Anthropic API key directly.") }
                ]
                readonly property var selectedProvider: providers[Math.max(0, providerSelector.currentIndex)]
                readonly property bool apiMode: selectedProvider.key === "api"

                function submit() {
                    if (!usagePage.online || !usagePage.adding || !addButton.enabled)
                        return
                    if (apiMode) {
                        usagePage.dispatchRequested("add_api_key_submitted", JSON.stringify({
                            "name": accountNameField.text.trim() || null,
                            "api_key": apiKeyField.text
                        }))
                        apiKeyField.text = ""
                    } else {
                        usagePage.dispatchRequested("login_started", JSON.stringify({ "provider": selectedProvider.key }))
                    }
                    usagePage.toggleAdding()
                }

                ColumnLayout {
                    id: addFields
                    x: 12
                    y: 12
                    width: parent.width - 24
                    spacing: 12
                    IslandSegmentedControl {
                        id: providerSelector
                        Layout.fillWidth: true
                        model: addPanel.providers.map(provider => provider.label)
                        Accessible.name: qsTr("Account provider")
                        onActivated: function(index) {
                            currentIndex = index
                            if (!addPanel.apiMode)
                                apiKeyField.clear()
                        }
                    }
                    Text {
                        Layout.fillWidth: true
                        text: addPanel.selectedProvider.description
                        color: IslandTheme.secondaryText
                        font.family: IslandTheme.fontFamily
                        font.pixelSize: 11
                        wrapMode: Text.Wrap
                    }
                    IslandTextField {
                        id: accountNameField
                        Layout.fillWidth: true
                        visible: addPanel.apiMode
                        placeholderText: qsTr("Account label (optional)")
                        maximumLength: 120
                    }
                    IslandTextField {
                        id: apiKeyField
                        Layout.fillWidth: true
                        visible: addPanel.apiMode
                        placeholderText: qsTr("Anthropic API key")
                        echoMode: TextInput.Password
                        inputMethodHints: Qt.ImhSensitiveData | Qt.ImhNoPredictiveText
                        passwordCharacter: "•"
                        maximumLength: 4096
                        onAccepted: addPanel.submit()
                    }
                    IslandButton {
                        id: addButton
                        Layout.fillWidth: true
                        text: addPanel.selectedProvider.action
                        enabled: !usagePage.loginActive && (!addPanel.apiMode || apiKeyField.length > 0)
                        highlighted: true
                        accentColor: "#563429"
                        onClicked: addPanel.submit()
                    }
                }
            }

            Rectangle {
                id: loginPanel
                objectName: "usage-login-state"
                visible: usagePage.showLogin && !usagePage.adding
                width: parent.width
                implicitHeight: loginContent.implicitHeight + 36
                radius: 12
                color: "#101010"
                ColumnLayout {
                    id: loginContent
                    x: 18
                    y: 18
                    width: parent.width - 36
                    spacing: 12
                    BusyIndicator {
                        Layout.alignment: Qt.AlignHCenter
                        running: usagePage.loginActive && visible
                        visible: usagePage.loginActive
                        Layout.preferredWidth: 30
                        Layout.preferredHeight: 30
                    }
                    Text {
                        Layout.fillWidth: true
                        text: usagePage.loginMessage()
                        color: usagePage.login.phase === "error" ? IslandTheme.red : IslandTheme.primaryText
                        font.family: IslandTheme.fontFamily
                        font.pixelSize: 13
                        font.weight: Font.DemiBold
                        horizontalAlignment: Text.AlignHCenter
                        textFormat: Text.PlainText
                        wrapMode: Text.Wrap
                    }
                    Text {
                        Layout.fillWidth: true
                        visible: usagePage.loginActive && usagePage.hasValue(usagePage.login.provider)
                        text: qsTr("Signing in to %1").arg(usagePage.providerLabel(usagePage.login.provider))
                        font.family: IslandTheme.monoFamily
                        font.pixelSize: 10
                        color: IslandTheme.tertiaryText
                        horizontalAlignment: Text.AlignHCenter
                    }
                    ColumnLayout {
                        visible: usagePage.login.phase === "pending" && (usagePage.hasValue(usagePage.login.verification_uri)
                                 || usagePage.hasValue(usagePage.login.user_code))
                        Layout.fillWidth: true
                        spacing: 8
                        Text {
                            Layout.fillWidth: true
                            text: usagePage.login.verification_uri || ""
                            textFormat: Text.PlainText
                            color: IslandTheme.blue
                            horizontalAlignment: Text.AlignHCenter
                            elide: Text.ElideMiddle
                        }
                        Text {
                            Layout.fillWidth: true
                            text: usagePage.login.user_code || ""
                            textFormat: Text.PlainText
                            color: IslandTheme.primaryText
                            horizontalAlignment: Text.AlignHCenter
                            font.family: IslandTheme.monoFamily
                            font.pixelSize: 14
                        }
                        RowLayout {
                            objectName: "usage-verification-actions"
                            spacing: IslandTheme.spaceSm
                            Layout.alignment: Qt.AlignHCenter
                            IslandButton {
                                text: qsTr("Open link")
                                enabled: usagePage.isHttpUrl(usagePage.login.verification_uri)
                                onClicked: usagePage.dispatchRequested("open_url_requested",
                                    JSON.stringify({ "url": usagePage.login.verification_uri }))
                            }
                            IslandButton {
                                text: qsTr("Copy code")
                                enabled: usagePage.hasValue(usagePage.login.user_code)
                                onClicked: usagePage.dispatchRequested("copy_text_requested",
                                    JSON.stringify({ "text": usagePage.login.user_code }))
                            }
                        }
                    }
                    IslandButton {
                        Layout.alignment: Qt.AlignHCenter
                        text: usagePage.loginCancelling ? qsTr("Cancelling…")
                            : usagePage.loginActive ? qsTr("Cancel") : qsTr("Done")
                        enabled: !usagePage.loginCancelling && usagePage.login.phase !== "starting"
                        onClicked: {
                            if (usagePage.loginActive)
                                usagePage.dispatchRequested("login_cancelled", "{}")
                            else
                                usagePage.dismissedLogin = usagePage.login.phase
                        }
                    }
                }
            }

            StartCoding {
                id: coding
                width: parent.width
                visible: usagePage.workspaceVisible
                remote: usagePage.connection.remote === true
                online: usagePage.online
                snapshotMode: usagePage.snapshotMode
                reducedMotion: usagePage.reducedMotion
                bridge: usagePage.codingController
                workspace: usagePage.triageHost
            }
            Item { height: 20; width: 1; visible: usagePage.workspaceVisible }
            AttentionSection {
                id: attentionTop
                objectName: "needs-attention"
                width: parent.width
                minimized: false
                visible: usagePage.workspaceVisible && rows.length > 0
            }
            Item { height: 16; width: 1; visible: usagePage.workspaceVisible && attentionTop.rows.length > 0 }

            Flow {
                id: providerCounterFlow
                width: parent.width
                height: childrenRect.height + 8
                spacing: IslandTheme.iconTextGap
                visible: usagePage.advancedVisible && providerCounterRepeater.count > 0 && usagePage.workspaceVisible
                Repeater {
                    id: providerCounterRepeater
                    model: usagePage.providerCounters()
                    delegate: Text {
                        required property var modelData
                        text: qsTr("%1 · %2 in flight").arg(usagePage.providerLabel(modelData.provider)).arg(modelData.count)
                        textFormat: Text.PlainText
                        color: IslandTheme.secondaryText
                        font.family: IslandTheme.monoFamily
                        font.pixelSize: 10
                    }
                }
            }
            GridLayout {
                id: grid
                visible: usagePage.workspaceVisible
                width: parent.width
                columns: width >= 470 ? 2 : 1
                uniformCellWidths: true
                columnSpacing: IslandTheme.peerGap
                rowSpacing: IslandTheme.peerGap

                // Polls replace the array. Keep cards alive when only readings change.
                Repeater {
                    id: tileRepeater
                    model: usagePage.accounts.length
                    delegate: Rectangle {
                        id: accountCard
                        required property int index
                        readonly property var account: usagePage.objectOrEmpty(usagePage.accounts[index])
                        readonly property var tokenExpiry: usagePage.objectOrEmpty(account.token_expiry)
                        readonly property var weekly: usagePage.namedGauge(account, "seven_day")
                        readonly property var fable: usagePage.namedGauge(account, "fable_weekly")
                        readonly property string plan: usagePage.planName(account)
                        readonly property bool team: account.account_type === "team" && plan !== "Team"
                        readonly property string pool: usagePage.poolSummary(account)
                        readonly property bool busy: usagePage.hasValue(account.busy_action)
                        readonly property bool paused: account.paused === true
                        readonly property bool current: usagePage.accountIsCurrent(account)
                        readonly property bool expired: account.status === "auth_failed" || tokenExpiry.state === "expired"
                        readonly property bool failed: expired || account.healthy === false
                        readonly property bool lifted: cardHover.hovered || activeFocus
                            || (accountMenu.visible && usagePage.actionAccountId === account.id)
                        readonly property string planColor: {
                            if (paused)
                                return "#514339"
                            if (account.provider === "gemini")
                                return "#5689ea"
                            if (plan === "Max5")
                                return "#ffb300"
                            if (plan === "Max20" || plan === "Max" || plan === "ProMax"
                                    || (plan === "Pro" && account.provider === "codex"))
                                return "#ff4d4d"
                            return "#ececec"
                        }
                        objectName: "usage-account-" + index
                        Layout.fillWidth: true
                        Layout.fillHeight: true
                        Layout.minimumWidth: 0
                        Layout.preferredWidth: 1
                        implicitHeight: cardBody.implicitHeight + 20
                        radius: 10
                        color: paused ? (lifted ? "#30291f" : "#211e18")
                            : lifted ? "#1b1b1b" : "#121212"
                        border.color: activeFocus ? IslandTheme.focus : "transparent"
                        border.width: activeFocus ? 1 : 0
                        activeFocusOnTab: true
                        Accessible.role: Accessible.Button
                        Accessible.name: usagePage.accountDisplay(account)
                        Accessible.description: usagePage.providerLabel(account.provider) + " · " + reading.description()
                        Accessible.onPressAction: openActions(width - 20, 20)
                        Keys.onMenuPressed: openActions(width - 20, 20)
                        Keys.onReturnPressed: openActions(width - 20, 20)
                        Keys.onSpacePressed: openActions(width - 20, 20)
                        Behavior on color {
                            enabled: !usagePage.reducedMotion
                            ColorAnimation { duration: 100; easing.type: Easing.OutQuad }
                        }
                        function openActions(x, y) {
                            usagePage.accountMenuAt(account, accountCard, x, y)
                        }

                        HoverHandler { id: cardHover }
                        TapHandler {
                            acceptedButtons: Qt.RightButton
                            onTapped: function(point) {
                                accountCard.openActions(point.position.x, point.position.y)
                            }
                        }

                        Column {
                            id: cardBody
                            x: 12
                            y: 10
                            width: Math.max(0, parent.width - 24)
                            opacity: accountCard.paused ? 0.83 : 1

                            RowLayout {
                                width: parent.width
                                height: accountCard.plan || accountCard.team || accountCard.failed ? 19 : 16
                                spacing: 8
                                Item {
                                    Layout.preferredWidth: 16
                                    Layout.preferredHeight: 16
                                    Image {
                                        anchors.fill: parent
                                        source: usagePage.providerMark(accountCard.account.provider)
                                        sourceSize: Qt.size(32, 32)
                                        fillMode: Image.PreserveAspectFit
                                        smooth: true
                                        opacity: accountCard.paused ? 0.65 : 1
                                        Accessible.name: usagePage.providerLabel(accountCard.account.provider)
                                    }
                                    Text {
                                        anchors.centerIn: parent
                                        visible: usagePage.providerMark(accountCard.account.provider) === ""
                                        text: usagePage.providerLabel(accountCard.account.provider)[0]
                                        font.pixelSize: 12
                                        font.weight: Font.DemiBold
                                        color: IslandTheme.primaryText
                                    }
                                }
                                NameLabel {
                                    Layout.fillWidth: true
                                    Layout.minimumWidth: 10
                                    label: usagePage.accountDisplay(accountCard.account)
                                }
                                BusyIndicator {
                                    visible: accountCard.busy
                                    running: visible
                                    Layout.preferredWidth: 15
                                    Layout.preferredHeight: 15
                                    Accessible.name: usagePage.optionalText(accountCard.account.busy_action)
                                }
                                Capsule {
                                    visible: accountCard.plan !== ""
                                    text: accountCard.plan
                                    color: accountCard.planColor
                                    ink: !accountCard.paused && (color.toString() === "#ececec"
                                        || accountCard.plan === "Max5") ? "#242424" : "#f7f7f7"
                                }
                                Capsule {
                                    visible: accountCard.team
                                    text: qsTr("TEAM")
                                    color: "#303030"
                                }
                                Capsule {
                                    visible: accountCard.failed && !accountCard.paused
                                    text: accountCard.expired ? "EXP" : "ERR"
                                    color: accountCard.expired ? "#f2ac18" : IslandTheme.red
                                    ink: accountCard.expired ? "#242424" : "#ffffff"
                                }
                            }
                            Item { height: 10; width: 1 }
                            UsageGauge {
                                id: reading
                                objectName: "account-gauge"
                                width: parent.width
                                weekly: accountCard.weekly
                                fable: accountCard.fable
                                showTokenExpiry: usagePage.showTokenExpiry
                                tokenExpiry: accountCard.tokenExpiry
                                clockMs: usagePage.clockMs
                                muted: accountCard.paused
                                reducedMotion: usagePage.reducedMotion
                            }
                            RowLayout {
                                visible: accountCard.pool !== ""
                                width: parent.width
                                height: 21
                                spacing: 5
                                IslandIcon {
                                    Layout.topMargin: 8
                                    name: String(accountCard.account.pool).startsWith("key:") ? "key" : "stack"
                                    size: 10
                                    color: "#08c2c4"
                                }
                                Text {
                                    objectName: "account-pool-label"
                                    Layout.topMargin: 8
                                    Layout.fillWidth: true
                                    text: accountCard.pool
                                    color: "#08c2c4"
                                    font.family: IslandTheme.monoFamily
                                    font.weight: Font.DemiBold
                                    font.pixelSize: 10
                                    textFormat: Text.PlainText
                                    elide: Text.ElideMiddle
                                }
                            }
                            Item {
                                width: parent.width
                                // Keep row height independent of the width-driven wrapped
                                // label. Qt's layout negotiation cannot depend on itself.
                                height: accountCard.failed || (accountCard.account.blocked_reason && !accountCard.paused)
                                    ? 36 : 20
                                Text {
                                    id: accountWarning
                                    y: 8
                                    width: parent.width - 24
                                    visible: accountCard.paused || accountCard.account.healthy === false
                                        || accountCard.tokenExpiry.state === "expired" || accountCard.expired
                                        || (accountCard.account.warning_level === "critical" && !accountCard.fable.constraining)
                                        || usagePage.hasValue(accountCard.account.blocked_reason)
                                        || accountCard.account.status === "degraded"
                                    text: accountCard.paused ? qsTr("Paused")
                                        : usagePage.warningMessage(accountCard.account)
                                    textFormat: Text.PlainText
                                    color: accountCard.failed ? IslandTheme.red : "#efa835"
                                    font.family: IslandTheme.fontFamily
                                    font.pixelSize: 10
                                    wrapMode: Text.Wrap
                                    maximumLineCount: 2
                                    elide: Text.ElideRight
                                    HoverHandler { id: warningHover }
                                    FullTextHint {
                                        visible: accountWarning.truncated && warningHover.hovered
                                        text: accountWarning.text
                                    }
                                }
                                Text {
                                    anchors.bottom: parent.bottom
                                    visible: !usagePage.advancedVisible && !accountWarning.visible && accountCard.lifted
                                        && Number(accountCard.account.in_flight) > 0
                                    text: qsTr("Active")
                                    font.pixelSize: 10
                                    color: IslandTheme.secondaryText
                                }
                                IslandButton {
                                    id: accountActionsButton
                                    objectName: "account-actions"
                                    anchors.right: parent.right
                                    anchors.bottom: parent.bottom
                                    anchors.bottomMargin: -5
                                    width: 24
                                    height: 20
                                    flat: true
                                    text: "⋯"
                                    display: AbstractButton.TextOnly
                                    leftPadding: 1
                                    rightPadding: 1
                                    font.pixelSize: 16
                                    enabled: !accountCard.busy && usagePage.online
                                    opacity: accountCard.lifted || visualFocus || usagePage.advancedVisible ? 1 : 0
                                    Accessible.name: qsTr("Account actions")
                                    onClicked: accountCard.openActions(accountCard.width - 24, y + parent.y)
                                    Behavior on opacity {
                                        enabled: !usagePage.reducedMotion
                                        NumberAnimation { duration: 80 }
                                    }
                                }
                            }
                            Column {
                                width: parent.width
                                visible: usagePage.advancedVisible
                                spacing: 5
                                Text {
                                    width: parent.width
                                    text: (accountCard.current ? qsTr("Current") + " · " : "")
                                        + usagePage.optionalText(accountCard.account.status)
                                        + " · " + qsTr("%1 in flight").arg(usagePage.optionalText(accountCard.account.in_flight))
                                    color: IslandTheme.secondaryText
                                    font.family: IslandTheme.monoFamily
                                    font.pixelSize: 10
                                    textFormat: Text.PlainText
                                    elide: Text.ElideRight
                                }
                                Text {
                                    width: parent.width
                                    text: qsTr("Token · %1").arg(usagePage.tokenExpirySummary(accountCard.account))
                                    ToolTip.visible: expiryHover.hovered
                                    ToolTip.text: usagePage.tokenExpiryDetails(accountCard.account)
                                    color: accountCard.expired ? IslandTheme.red : IslandTheme.secondaryText
                                    font.family: IslandTheme.monoFamily
                                    font.pixelSize: 10
                                    textFormat: Text.PlainText
                                    elide: Text.ElideRight
                                    HoverHandler { id: expiryHover }
                                }
                                Repeater {
                                    model: usagePage.advancedVisible ? usagePage.visibleGauges(accountCard.account) : []
                                    delegate: Text {
                                        required property var modelData
                                        width: parent.width
                                        text: usagePage.gaugeLabel(modelData) + " · " + usagePage.gaugeUsed(modelData)
                                            + (modelData.available ? " · " + usagePage.gaugeReset(modelData) : "")
                                            + (modelData.constraining ? " · " + qsTr("limiting") : "")
                                        font.family: IslandTheme.monoFamily
                                        font.pixelSize: 10
                                        textFormat: Text.PlainText
                                        color: modelData.constraining ? IslandTheme.red : IslandTheme.secondaryText
                                        wrapMode: Text.Wrap
                                    }
                                }
                            }
                        }
                    }
                }
                Item {
                    visible: usagePage.accounts.length === 1 && grid.columns === 2
                    Layout.fillWidth: true
                    Layout.preferredWidth: 1
                }
            }

            Column {
                id: verificationReceiptSection
                objectName: "usage-verification-receipts"
                width: parent.width
                visible: usagePage.visibleUsageReceipts().length > 0 && !usagePage.adding
                spacing: 6
                topPadding: 8
                Repeater {
                    model: usagePage.visibleUsageReceipts()
                    delegate: RowLayout {
                        id: receiptRow
                        required property var modelData
                        readonly property bool failure: modelData.outcome === "failed"
                        width: parent.width
                        spacing: 6
                        visible: !failure || usagePage.receiptKey(modelData) !== usagePage.dismissedReceipt
                        IslandIcon {
                            Layout.alignment: Qt.AlignTop
                            size: 11
                            name: receiptRow.failure ? "warning" : "check"
                            color: receiptRow.failure ? IslandTheme.amber : IslandTheme.secondaryText
                        }
                        ColumnLayout {
                            Layout.fillWidth: true
                            spacing: 3
                            Text {
                                Layout.fillWidth: true
                                text: (receiptRow.failure && receiptRow.modelData.operation === "assign_pool"
                                        ? qsTr("Pool not changed") : usagePage.receiptSummary(receiptRow.modelData))
                                    + " · " + usagePage.optionalText(receiptRow.modelData.message)
                                color: receiptRow.failure ? IslandTheme.amber : IslandTheme.primaryText
                                font.family: IslandTheme.fontFamily
                                font.pixelSize: 11
                                textFormat: Text.PlainText
                                wrapMode: Text.Wrap
                            }
                            Text {
                                visible: usagePage.advancedVisible
                                text: usagePage.receiptTiming(receiptRow.modelData)
                                font.family: IslandTheme.monoFamily
                                font.pixelSize: 10
                                textFormat: Text.PlainText
                                color: IslandTheme.tertiaryText
                            }
                        }
                        IslandButton {
                            visible: receiptRow.failure
                            flat: true
                            Layout.preferredHeight: 18
                            Layout.preferredWidth: 18
                            icon.name: "close"
                            icon.width: 10
                            display: AbstractButton.IconOnly
                            Accessible.name: qsTr("Dismiss")
                            onClicked: usagePage.dismissedReceipt = usagePage.receiptKey(receiptRow.modelData)
                        }
                    }
                }
            }
            Item { width: 1; height: 20; visible: usagePage.workspaceVisible && attentionBottom.rows.length > 0 }
            AttentionSection {
                id: attentionBottom
                objectName: "attention-minimized"
                width: parent.width
                minimized: true
                visible: usagePage.workspaceVisible && rows.length > 0
            }
        }
    }

    component Capsule: Rectangle {
        id: capsule
        property alias text: title.text
        property color ink: "#efefef"
        radius: 10
        implicitHeight: 19
        implicitWidth: title.implicitWidth + 16
        Text {
            id: title
            anchors.centerIn: parent
            font.family: IslandTheme.monoFamily
            font.pixelSize: 9
            font.weight: Font.DemiBold
            textFormat: Text.PlainText
            color: capsule.ink
        }
    }

    function receiptKey(receipt) {
        return String(receipt.id) + ":" + receipt.started_at_ms
    }

    // Basic.MenuItem normally fills with palette.light/midlight and paints
    // text with windowText. Those roles can all be white on a light desktop.
    component AccountMenuItem: Basic.MenuItem {
        id: row
        property bool destructive: false
        // The menu moves highlighted with the pointer and arrow keys. Hover
        // alone can stay on the previous item after keyboard navigation.
        readonly property bool selected: enabled && (highlighted || down)
        readonly property color ink: !enabled ? "#a5a5aa"
            : destructive ? (selected ? "#ffe3e1" : "#ff756f")
            : selected ? "#ffffff" : IslandTheme.primaryText
        hoverEnabled: true
        implicitHeight: 27
        verticalPadding: 0
        leftPadding: 8 + (mirrored ? (subMenu ? 16 : 0) : (checkable ? 18 : 0))
        rightPadding: 8 + (mirrored ? (checkable ? 18 : 0) : (subMenu ? 16 : 0))
        contentItem: Text {
            text: row.text
            textFormat: Text.PlainText
            font.family: IslandTheme.fontFamily
            font.pixelSize: 13
            color: row.ink
            verticalAlignment: Text.AlignVCenter
            elide: Text.ElideMiddle
        }
        indicator: IslandIcon {
            visible: row.checkable && row.checked
            x: row.mirrored ? row.width - width - 8 : 8
            anchors.verticalCenter: parent.verticalCenter
            name: "check"
            size: 13
            weight: 2
            color: row.ink
        }
        arrow: IslandIcon {
            visible: !!row.subMenu
            x: row.mirrored ? 8 : row.width - width - 8
            anchors.verticalCenter: parent.verticalCenter
            name: row.mirrored ? "chevron-left" : "chevron-right"
            size: 11
            weight: 2
            color: row.ink
        }
        background: Rectangle {
            radius: 6
            color: !row.selected ? "transparent"
                : row.destructive ? (row.down ? "#73212b" : "#8c2630")
                : row.down ? "#004da6" : "#0861c9"
        }
    }

    component AccountMenu: Basic.Menu {
        width: Math.min(235, Math.max(140, usagePage.width - 20))
        padding: 4
        delegate: AccountMenuItem {}
        background: Rectangle {
            color: IslandTheme.popover
            radius: 10
            border.color: IslandTheme.borderStrong
        }
    }

    AccountMenu {
        id: accountMenu
        objectName: "account-menu"
        AccountMenuItem {
            text: usagePage.selectedAccount.paused === true ? qsTr("Resume") : qsTr("Pause")
            enabled: usagePage.actionEnabled
            onTriggered: if (usagePage.actionEnabled) usagePage.dispatchRequested("pause_account_requested",
                JSON.stringify({ "account": usagePage.selectedAccount.id, "paused": !usagePage.selectedAccount.paused }))
        }
        AccountMenu {
            id: poolMenu
            objectName: "account-pool-menu"
            title: qsTr("Pool")
            enabled: usagePage.actionEnabled
            Instantiator {
                model: usagePage.poolChoices(usagePage.selectedAccount)
                delegate: AccountMenuItem {
                    id: poolItem
                    required property var modelData
                    text: modelData.title
                    checkable: true
                    checked: modelData.checked === true
                    enabled: modelData.enabled === true && usagePage.actionEnabled
                    onTriggered: {
                        poolItem.checked = Qt.binding(function() {
                            return poolItem.modelData.checked === true
                        })
                        usagePage.assignPool(usagePage.selectedAccount, modelData.pool, false)
                    }
                }
                onObjectAdded: function(index, object) { poolMenu.insertItem(index, object) }
                onObjectRemoved: function(index, object) { poolMenu.removeItem(object) }
            }
        }
        AccountMenu {
            id: untilResetMenu
            objectName: "account-pool-until-reset-menu"
            title: qsTr("Until next reset")
            enabled: usagePage.actionEnabled && usagePage.poolKeys.length > 0
            Instantiator {
                model: usagePage.untilResetChoices(usagePage.selectedAccount, true)
                delegate: AccountMenuItem {
                    id: untilResetItem
                    required property var modelData
                    text: modelData.title
                    checkable: true
                    checked: modelData.checked === true
                    enabled: usagePage.actionEnabled
                    onTriggered: {
                        untilResetItem.checked = Qt.binding(function() {
                            return untilResetItem.modelData.checked === true
                        })
                        usagePage.assignPool(usagePage.selectedAccount, modelData.pool, true)
                    }
                }
                onObjectAdded: function(index, object) { untilResetMenu.insertItem(index, object) }
                onObjectRemoved: function(index, object) { untilResetMenu.removeItem(object) }
            }
        }
        Basic.MenuSeparator {
            horizontalPadding: 8
            verticalPadding: 4
            contentItem: Rectangle { implicitHeight: 1; color: "#545458" }
        }
        AccountMenuItem {
            text: qsTr("Remove…")
            enabled: usagePage.actionEnabled
            destructive: true
            onTriggered: if (usagePage.actionEnabled) removeDialog.open()
        }
    }

    IslandDialog {
        id: removeDialog
        objectName: "remove-account-confirmation"
        modal: true
        focus: true
        parent: Overlay.overlay
        anchors.centerIn: parent
        width: Math.min(440, Math.max(180, usagePage.width - 32))
        title: qsTr("Remove account?")
        standardButtons: Dialog.Cancel | Dialog.Ok

        onOpened: standardButton(Dialog.Ok).text = qsTr("Remove")
        onAccepted: {
            if (usagePage.actionEnabled)
                usagePage.dispatchRequested("remove_account_confirmed",
                    JSON.stringify({ "account": usagePage.selectedAccount.id }))
        }
        contentItem: ColumnLayout {
            Text {
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                text: qsTr("Remove %1 from llmux? This cannot be undone.")
                    .arg(usagePage.accountDisplay(usagePage.selectedAccount))
                textFormat: Text.PlainText
                font.family: IslandTheme.fontFamily
                font.pixelSize: 13
                color: IslandTheme.primaryText
                wrapMode: Text.Wrap
            }
        }
    }
}
