pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Qt.labs.platform as Platform
import org.kde.kirigami as Kirigami
import io.twolab.LlmuxIslands 1.0

Kirigami.ApplicationWindow {
    id: root

    readonly property var uiState: parseState(controller.stateJson)
    readonly property var connection: uiState.connection || ({})
    readonly property var windowState: uiState.window || ({})
    readonly property string selectedSurface: uiState.navigation || "usage"
    readonly property int totalInFlight: inFlightTotal(windowState.provider_in_flight)
    readonly property bool trayNeedsAttention: healthNeedsAttention()
    readonly property bool trayAvailable: trayLoader.item !== null
        && trayLoader.item.available === true
    readonly property bool semanticOpen: windowState.open === true
    // A Wayland layer surface stacks above ordinary file dialogs. Keep the
    // Usage page and semantic pin alive, but tuck the overlay out of the way.
    readonly property bool yieldingToPicker: controller.surfaceMode === "wayland-layer-shell"
        && usageLoader.item?.choosingFolder === true
    readonly property bool panelPresented: semanticOpen && !yieldingToPicker
    // Keep window metrics in the reducer. Only this scene graph changes on
    // animation frames. The backing window grows once before a reveal and
    // shrinks once after a collapse, including an interrupted one.
    readonly property int hoverOpenDelay: 300
    readonly property int leaveCloseDelay: 500
    readonly property bool hoverOpened: semanticOpen && windowState.open_reason === "hover"
    readonly property bool editing: activeFocusItem instanceof TextInput || activeFocusItem instanceof TextEdit
    // Passive notifications and hover tooltips also live in Kirigami's
    // overlay. Only a focused popup should suspend shell input.
    readonly property bool blockingPopup: Overlay.overlay !== null && Overlay.overlay.activeFocus
    readonly property bool blocked: blockingPopup
        || (surfaceLoader.item !== null && surfaceLoader.item.blocksIslandClose === true)
    readonly property bool blocksAutoClose: blocked || editing || insidePress.pressed
    property bool nativeReducedMotion: false
    readonly property bool reducedMotion: nativeReducedMotion || controller.snapshotMode
        || controller.smokeMode || Kirigami.Units.longDuration === 0
    property string previousPage: "usage"
    // Session only. Switching pages recreates their editors but retains the
    // chosen local project and dismissed notices until the app exits.
    property var usageTriage: ({})
    property url codingProject
    property string codingClient: "claude"
    property bool openConnectionSettings: false
    readonly property Loader surfaceLoader: selectedSurface === "menu" ? menuLoader
        : selectedSurface === "statistics" ? statsLoader : usageLoader
    readonly property int sideInset: 31
    readonly property int bottomInset: 14
    readonly property int shadowDepth: 6
    readonly property int preferredWindowWidth: panelPresented
        ? pageWidth(selectedSurface) + 2 * sideInset
        : Math.max(240, Math.ceil(compactIsland.implicitWidth))
    readonly property int preferredWindowContentHeight: panelPresented
        ? expandedPreferredContentHeight() + shadowDepth
        : Math.max(44, Math.ceil(compactIsland.implicitHeight) + shadowDepth)
    readonly property rect islandFrame: Qt.rect(silhouette.x, 0, silhouette.width, silhouette.height)
    readonly property real topCurve: silhouette.topRadius
    readonly property real bottomCurve: silhouette.bottomRadius
    property int reservedWidth: 0
    property int reservedHeight: 0
    property bool shrinkAfterFrame: false
    // X11 displays the old pixmap at the new left edge until the next
    // repaint. Keep the horizontal centre fixed there and let the mask
    // pass the transparent wings through. Wayland commits atomically.
    readonly property int backingWidth: controller.surfaceMode === "x11-positioned"
        ? pageWidth("usage") + 2 * sideInset : 0
    property bool waitForExit: false

    readonly property var snapshotSurfaces: ["usage", "usage-advanced", "statistics", "statistics-advanced", "receipts", "menu", "menu-advanced"]
    property bool surfaceConfigured: false
    property bool noTrayFallback: false
    property bool bootPresentationStarted: false
    property bool focusedEditor: false
    property bool quitRequested: false
    property bool snapshotCaptureBusy: false
    property int snapshotCaptureAttempts: 0
    property int snapshotIndex: -1
    property string dispatchError: ""

    function emptyState() {
        return {
            "schema_version": 1,
            "revision": 0,
            "lifecycle": "starting",
            "window": {
                "open": false,
                "provider_in_flight": {}
            },
            "navigation": "usage",
            "connection": {
                "endpoint_display": "http://127.0.0.1:3456",
                "error": null
            },
            "usage": {
                "accounts": [],
                "current_by_group": {},
                "provider_in_flight": {},
                "login": { "phase": "idle" }
            },
            "statistics": {},
            "settings": {},
            "operation": null,
            "notices": [],
            "verification_receipts": []
        }
    }

    function parseState(raw) {
        try {
            var parsed = JSON.parse(raw)
            return parsed !== null && typeof parsed === "object"
                ? parsed : emptyState()
        } catch (error) {
            return emptyState()
        }
    }

    function routeDispatch(action, payload) {
        var payloadJson = typeof payload === "string"
            ? payload : JSON.stringify(payload || {})
        controller.dispatch(action, payloadJson)
    }

    function publishDesktopCapabilities() {
        var trayAvailable = root.trayAvailable
        routeDispatch("desktop_capabilities_changed", {
            "tray_available": trayAvailable,
            // This shell delivers native notification UI through the Qt tray
            // adapter. Sound preview remains a separate best-effort adapter.
            "notifications_available": trayAvailable
        })
        synchronizeTrayFallback(trayAvailable)
    }

    function synchronizeTrayFallback(trayAvailable) {
        if (!surfaceConfigured || controller.smokeMode || controller.snapshotMode)
            return

        var fallbackRequired = !trayAvailable
        if (noTrayFallback === fallbackRequired)
            return

        noTrayFallback = fallbackRequired
        if (fallbackRequired && !semanticOpen)
            requestOpen("boot")
    }

    function selectSurface(surface) {
        if (!controller.snapshotMode)
            pinIsland()
        routeDispatch("navigation_selected", { "navigation": surface })
    }

    function toggleMenu() {
        if (blocked)
            return
        selectSurface(selectedSurface === "menu" ? root.previousPage : "menu")
    }

    function requestOpen(reason) {
        leaveCloseTimer.stop()
        routeDispatch("open_requested", { "reason": reason })
    }

    function pinIsland() {
        if (semanticOpen && (hoverOpened || windowState.open_reason === "boot"))
            requestOpen("click")
    }

    function requestClose() {
        if (!blocked) {
            waitForExit = islandPointer.hovered
            routeDispatch("close_requested", {})
        }
    }

    function hoverChanged() {
        compactHoverOpenTimer.stop()
        leaveCloseTimer.stop()
        if (!islandPointer.hovered)
            waitForExit = false
        if (blocked || waitForExit)
            return
        if (islandPointer.hovered && !semanticOpen)
            compactHoverOpenTimer.restart()
        else if (!islandPointer.hovered && hoverOpened)
            leaveCloseTimer.restart()
    }

    function finiteMetric(value, fallback) {
        var number = Number(value)
        return isFinite(number) && number > 0 ? Math.round(number) : fallback
    }

    function selectedScreenDimension(name, fallback) {
        if (root.screen === null || root.screen === undefined)
            return fallback
        return finiteMetric(root.screen[name], fallback)
    }

    function pageWidth(surface) {
        var desired = surface === "menu" ? 480 : 600
        var available = selectedScreenDimension("width", 800) - 2 * sideInset
        return controller.snapshotMode ? desired : Math.max(178, Math.min(desired, available))
    }

    function expandedPreferredContentHeight() {
        var item = surfaceLoader.item
        var screenHeight = selectedScreenDimension("height", 720)
        if (!controller.snapshotMode) {
            // Keep the Statistics tabs at one height, even for an empty tab.
            // Long lists scroll inside the panel, as on macOS.
            if (selectedSurface === "statistics")
                return Math.max(152, Math.min(640, screenHeight - 72))
            if (selectedSurface === "menu") {
                var details = item && (item.connectionExpanded || item.eventsExpanded || item.advancedVisible)
                return Math.max(152, Math.min(details ? 700 : 520, screenHeight - 72))
            }
        }
        var pageHeight = item ? Number(item.preferredContentHeight) : 0
        if (!isFinite(pageHeight) || pageHeight <= 0)
            pageHeight = 260
        var full = Math.ceil(pageHeight) + expandedHeader.height + bottomInset
        var available = controller.snapshotMode ? 2160 - shadowDepth
            : screenHeight - 48 - shadowDepth
        return Math.max(152, Math.min(full, available, 2160 - shadowDepth))
    }

    function dispatchPreferredWindowMetrics() {
        if (!surfaceConfigured)
            return
        var width = preferredWindowWidth
        var contentHeight = preferredWindowContentHeight
        var shapeWidth = panelPresented ? width : compactIsland.implicitWidth
        var shapeHeight = panelPresented ? contentHeight - shadowDepth : compactIsland.implicitHeight
        if (motion.matches(shapeWidth, shapeHeight, panelPresented))
            return
        reservedWidth = Math.max(root.width, width)
        reservedHeight = Math.max(root.height, contentHeight)
        if (finiteMetric(windowState.width, 0) !== width
                || finiteMetric(windowState.content_height, 0) !== contentHeight) {
            routeDispatch("window_metrics_changed", {
                "width": width,
                "content_height": contentHeight
            })
        }
        motion.moveTo(shapeWidth, shapeHeight, panelPresented)
    }

    function settlePanel() {
        shrinkAfterFrame = false
        reservedWidth = 0
        reservedHeight = 0
        if (!semanticOpen && selectedSurface !== "usage")
            selectSurface("usage")
    }

    function screenId(screen, index) {
        var identity = [
            screen.name || "",
            screen.manufacturer || "",
            screen.model || "",
            screen.serialNumber || ""
        ].join("|")
        if (identity.replace(/\|/g, "").length === 0)
            identity = "index-" + index
        var hash = 2166136261
        for (var offset = 0; offset < identity.length; offset += 1) {
            hash ^= identity.charCodeAt(offset)
            hash = ((hash << 5) - hash) >>> 0
        }
        return "qt-screen:" + hash.toString(16)
    }

    function screenLabel(screen, index) {
        var name = screen.name || screen.model || qsTr("Screen %1").arg(index + 1)
        var width = Number(screen.width)
        var height = Number(screen.height)
        if (isFinite(width) && isFinite(height) && width > 0 && height > 0)
            return qsTr("%1 · %2×%3").arg(name).arg(width).arg(height)
        return name
    }

    function publishScreenInventory() {
        var inventory = []
        for (var index = 0; index < Application.screens.length; index += 1) {
            var screen = Application.screens[index]
            inventory.push({
                "id": screenId(screen, index),
                "label": screenLabel(screen, index)
            })
        }
        routeDispatch("screen_inventory_changed", { "screens": inventory })
    }

    function applySelectedScreen() {
        if (Application.screens.length === 0)
            return
        var semanticWindow = root.windowState || ({})
        var selected = semanticWindow.selected_screen_id || "auto"
        var target = Application.screens[0]
        if (selected !== "auto") {
            for (var index = 0; index < Application.screens.length; index += 1) {
                if (screenId(Application.screens[index], index) === selected) {
                    target = Application.screens[index]
                    break
                }
            }
        }
        if (!root.screen || root.screen.name !== target.name
                || root.screen.virtualX !== target.virtualX || root.screen.virtualY !== target.virtualY) {
            // Native screen changes can briefly take focus from this window.
            // Don't interpret that as a click outside the island.
            focusLossCloseTimer.stop()
            root.screen = target
        }
        if (controller.surfaceMode === "x11-positioned") {
            root.x = Number(target.virtualX) + (Number(target.width) - root.width) / 2
            root.y = Number(target.virtualY)
        }
    }

    function providerCount(provider) {
        var counts = windowState.provider_in_flight
        if (counts === null || typeof counts !== "object")
            return 0
        var count = Number(counts[provider])
        return isFinite(count) && count > 0 ? Math.floor(count) : 0
    }

    function inFlightTotal(counts) {
        var total = 0
        if (counts === null || typeof counts !== "object")
            return total
        for (var provider in counts) {
            if (!Object.prototype.hasOwnProperty.call(counts, provider))
                continue
            var count = Number(counts[provider])
            if (isFinite(count) && count > 0)
                total += count
        }
        return total
    }

    function connectionLabel() {
        if (uiState.lifecycle === "ready")
            return qsTr("Connected")
        if (uiState.lifecycle === "starting")
            return qsTr("Connecting")
        return qsTr("Offline")
    }

    function providerDisplayName(provider) {
        switch (String(provider).toLowerCase()) {
        case "claude": return qsTr("Claude")
        case "codex": return qsTr("Codex")
        case "grok": return qsTr("Grok")
        case "gemini": return qsTr("Gemini")
        case "api": return qsTr("API")
        default: return String(provider)
        }
    }

    function providerInFlightSummary(includeIdle) {
        var counts = windowState.provider_in_flight
        var providers = []
        if (counts !== null && typeof counts === "object") {
            var keys = Object.keys(counts).sort()
            for (var index = 0; index < keys.length; index += 1) {
                var count = Number(counts[keys[index]])
                if (isFinite(count) && count >= 0 && (includeIdle || count > 0)) {
                    providers.push(qsTr("%1 %2")
                        .arg(providerDisplayName(keys[index]))
                        .arg(Math.floor(count)))
                }
            }
        }
        if (providers.length > 0)
            return providers.join(" · ")
        return includeIdle ? qsTr("No provider grouping available") : qsTr("Idle")
    }

    function healthNeedsAttention() {
        if (uiState.lifecycle !== "ready" || connection.error)
            return true
        var usage = uiState.usage || ({})
        var accounts = Array.isArray(usage.accounts) ? usage.accounts : []
        for (var index = 0; index < accounts.length; index += 1) {
            var account = accounts[index] || ({})
            if (account.healthy === false
                    || account.warning_level === "warning"
                    || account.warning_level === "critical")
                return true
        }
        var notices = Array.isArray(uiState.notices) ? uiState.notices : []
        for (var noticeIndex = 0; noticeIndex < notices.length; noticeIndex += 1) {
            var level = String((notices[noticeIndex] || ({})).level || "")
            if (level === "warning" || level === "error")
                return true
        }
        return false
    }

    function trayStatusText() {
        if (uiState.lifecycle !== "ready")
            return qsTr("Connection attention · %1").arg(connectionLabel())
        if (connection.error)
            return qsTr("Connection attention · %1").arg(connection.error)
        if (trayNeedsAttention)
            return qsTr("Account health needs attention")
        return qsTr("Connected and healthy")
    }

    function trayTooltip() {
        return qsTr("llmux Islands\nProviders: %1\nTotal: %2 in flight\nStatus: %3")
            .arg(providerInFlightSummary(true))
            .arg(totalInFlight)
            .arg(trayStatusText())
    }

    function compactProviderSummary() {
        return providerInFlightSummary(false)
    }

    function beginStartupPresentation() {
        if (bootPresentationStarted || controller.smokeMode || controller.snapshotMode)
            return
        bootPresentationStarted = true
        requestOpen("boot")
        trayFallbackTimer.restart()
        startupBootCloseTimer.restart()
    }

    function beginSnapshotRun() {
        if (!controller.snapshotMode || snapshotIndex >= 0)
            return
        snapshotIndex = 0
        requestOpen("boot")
        selectSnapshotSurface(snapshotSurfaces[snapshotIndex])
        snapshotCaptureTimer.restart()
    }

    function snapshotRoute(name) {
        if (name === "usage-advanced")
            return "usage"
        if (name === "statistics-advanced" || name === "receipts")
            return "statistics"
        if (name === "menu-advanced")
            return "menu"
        return name
    }

    function selectSnapshotSurface(name) {
        selectSurface(snapshotRoute(name))
    }

    function failSnapshot(message) {
        console.error("Snapshot failure: " + message)
        dispatchError = message
        quitRequested = true
        controller.failHeadless(message)
    }

    function retrySnapshot(message) {
        snapshotCaptureAttempts += 1
        if (snapshotCaptureAttempts >= 50) {
            failSnapshot(message)
            return
        }
        snapshotCaptureTimer.restart()
    }

    function snapshotSurfaceCount(name) {
        var item = surfaceLoader.item
        if (item === null || item === undefined || typeof item[name] !== "function")
            return -1
        var count = Number(item[name]())
        return isFinite(count) ? count : -1
    }

    function snapshotSurfaceFlag(name) {
        var item = surfaceLoader.item
        return item !== null && item !== undefined && item[name] === true
    }

    function captureSnapshotSurface() {
        if (!controller.snapshotMode || snapshotCaptureBusy || snapshotIndex < 0)
            return
        if (!semanticOpen || surfaceLoader.status !== Loader.Ready
                || width !== preferredWindowWidth || height !== preferredWindowContentHeight
                || motion.moving || motion.reveal !== 1) {
            retrySnapshot(qsTr("Snapshot surface did not become ready"))
            return
        }

        snapshotCaptureBusy = true
        var surface = snapshotSurfaces[snapshotIndex]
        if ((surface === "usage-advanced" || surface === "statistics-advanced"
                || surface === "menu-advanced")
                && !snapshotSurfaceFlag("advancedVisible")) {
            snapshotCaptureBusy = false
            retrySnapshot(qsTr("Advanced snapshot surface did not become ready"))
            return
        }
        if ((surface === "usage" || surface === "usage-advanced")
                && snapshotSurfaceCount("renderedGaugeCount") < 1) {
            snapshotCaptureBusy = false
            retrySnapshot(qsTr("Usage snapshot rendered no quota gauges"))
            return
        }
        if (surface === "statistics-advanced"
                && (snapshotSurfaceCount("renderedHeatmapCellCount") < 1
                    || snapshotSurfaceCount("renderedServingAccountCount") < 1)) {
            snapshotCaptureBusy = false
            retrySnapshot(qsTr("Statistics snapshot rendered incomplete nested data"))
            return
        }
        if (surface === "receipts"
                && snapshotSurfaceCount("renderedVerificationReceiptCount") < 1) {
            snapshotCaptureBusy = false
            retrySnapshot(qsTr("Receipt snapshot rendered no verification receipt"))
            return
        }
        var outputPath = controller.snapshotDir + "/" + surface + ".png"
        var saveResult = function(result) {
            var saved = result !== null && result.saveToFile(outputPath)
            snapshotCaptureBusy = false
            if (!saved) {
                root.failSnapshot(qsTr("Failed to save %1 snapshot").arg(surface))
                return
            }

            snapshotIndex += 1
            snapshotCaptureAttempts = 0
            if (snapshotIndex >= snapshotSurfaces.length) {
                root.captureClosedSnapshot(0)
                return
            }
            selectSnapshotSurface(snapshotSurfaces[snapshotIndex])
            snapshotCaptureTimer.restart()
        }
        if (!snapshotTarget.grabToImage(saveResult, Qt.size(width, height)))
            failSnapshot(qsTr("Could not capture the Islands window"))
    }

    // Closed-island captures named like the macOS label snapshots
    // (label-c{claude}x{codex}-p0, colour loop at phase 0), at 2x, for a
    // display without a notch and with a 185-point notch.
    readonly property var closedSnapshots: [
        { "name": "label-c0x0-p0", "item": snapshotClosedIdle },
        { "name": "label-c3x2-p0", "item": snapshotClosedActive },
        { "name": "label-notch-c0x0-p0", "item": snapshotClosedNotchIdle },
        { "name": "label-notch-c3x2-p0", "item": snapshotClosedNotchActive }
    ]

    function captureClosedSnapshot(index) {
        if (index >= closedSnapshots.length) {
            root.quitRequested = true
            controller.exitHeadless(0)
            return
        }
        var entry = closedSnapshots[index]
        var item = entry.item
        var outputPath = controller.snapshotDir + "/" + entry.name + ".png"
        // grabToImage() returns false without calling back when it cannot
        // grab (a hidden window), which would stall the snapshot run.
        var accepted = item.grabToImage(function(result) {
            if (result === null || !result.saveToFile(outputPath)) {
                root.failSnapshot(qsTr("Failed to save %1 snapshot").arg(entry.name))
                return
            }
            root.captureClosedSnapshot(index + 1)
        }, Qt.size(item.width * 2, item.height * 2))
        if (!accepted)
            root.failSnapshot(qsTr("Could not capture %1 snapshot").arg(entry.name))
    }

    function automaticPollAllowed() {
        var retryAt = Number(connection.retry_at_ms)
        return !isFinite(retryAt) || retryAt <= 0 || Date.now() >= retryAt
    }

    function showNativeTrayMessage(payload) {
        var message
        try {
            message = JSON.parse(payload)
        } catch (error) {
            dispatchError = qsTr("Invalid notification payload")
            return
        }
        var tray = trayLoader.item
        if (tray !== null && tray.available) {
            tray.showMessage(
                String(message.title || qsTr("llmux Islands")),
                String(message.body || ""),
                Platform.SystemTrayIcon.Information,
                10000
            )
        }
    }

    // X11 positions the closed window before the native surface is ready.
    width: 260
    height: 44
    minimumWidth: 1
    minimumHeight: 1
    visible: surfaceConfigured && (semanticOpen || motion.reveal > 0
        || controller.surfaceMode === "wayland-layer-shell" || noTrayFallback)
    title: qsTr("llmux Islands")
    color: "transparent"
    background: Item {}
    palette.window: IslandTheme.panel
    palette.windowText: IslandTheme.primaryText
    palette.base: IslandTheme.field
    palette.alternateBase: IslandTheme.surface
    palette.text: IslandTheme.primaryText
    palette.button: IslandTheme.surface
    palette.buttonText: IslandTheme.primaryText
    palette.highlight: IslandTheme.primaryText
    palette.highlightedText: IslandTheme.panel
    palette.placeholderText: IslandTheme.tertiaryText

    IslandsController {
        id: controller
    }

    TextEdit {
        id: clipboardHelper
        visible: false
    }

    Connections {
        target: controller

        function onPlatformCommand(command, payload) {
            if (command === "open_url") {
                Qt.openUrlExternally(payload)
            } else if (command === "copy_text") {
                clipboardHelper.text = payload
                clipboardHelper.selectAll()
                clipboardHelper.copy()
                clipboardHelper.deselect()
            } else if (command === "quit") {
                root.quitRequested = true
                Qt.quit()
            } else if (command === "show_notification") {
                root.showNativeTrayMessage(payload)
            } else if (command === "dispatch_error") {
                root.dispatchError = payload
            }
        }
    }

    // Headless smoke tests and deterministic snapshot runs must never create a
    // native tray backend. Qt's tray object owns platform resources even while
    // invisible, and destroying those resources during a headless shutdown is
    // not reliable across Qt/platform-plugin combinations.
    Loader {
        id: trayLoader
        active: !controller.smokeMode && !controller.snapshotMode
        sourceComponent: trayComponent
    }

    Component {
        id: trayComponent

        Platform.SystemTrayIcon {
            visible: available
            tooltip: root.trayTooltip()
            // Qt's portable tray API does not expose StatusNotifierItem status.
            // A theme warning icon plus explicit tooltip/menu text is the honest
            // cross-desktop attention representation available here.
            icon.name: root.trayNeedsAttention ? "dialog-warning" : "io.twolab.LlmuxIslands"
            icon.source: root.trayNeedsAttention
                ? "" : "qrc:/icons/io.twolab.LlmuxIslands.svg"

            onActivated: function(reason) {
                if (!root.blocked && (reason === Platform.SystemTrayIcon.Trigger
                        || reason === Platform.SystemTrayIcon.DoubleClick
                        || reason === Platform.SystemTrayIcon.MiddleClick)) {
                    root.routeDispatch("tray_activated", {})
                }
            }

            onMessageClicked: root.requestOpen("notification")

            menu: Platform.Menu {
                Platform.MenuItem {
                    text: root.trayStatusText()
                    enabled: false
                }
                Platform.MenuItem {
                    text: qsTr("Providers: %1 · Total: %2")
                        .arg(root.providerInFlightSummary(true))
                        .arg(root.totalInFlight)
                    enabled: false
                }
                Platform.MenuSeparator {}
                Platform.MenuItem {
                    text: root.semanticOpen ? qsTr("Close") : qsTr("Open")
                    enabled: !root.blocked
                    onTriggered: root.routeDispatch("tray_activated", {})
                }
                Platform.MenuItem {
                    text: qsTr("Refresh")
                    onTriggered: root.routeDispatch("refresh_requested", { "source": "manual" })
                }
                Platform.MenuSeparator {}
                Platform.MenuItem {
                    text: qsTr("Quit")
                    onTriggered: root.routeDispatch("quit_requested", {})
                }
            }
        }
    }

    // Keep the label fixtures outside the transparent production window.
    Column {
        visible: controller.snapshotMode
        x: -1000
        y: 0
        z: -1
        spacing: 4
        // Each on a neutral backdrop: an item grab is opaque, and the island's
        // concave top corners and round bottom only show against a colour.
        component Backdrop: Rectangle {
            default property alias island: holder.data
            color: "#3a3a3a"
            width: holder.childrenRect.width
            height: holder.childrenRect.height
            Item { id: holder; anchors.fill: parent }
        }
        Backdrop { id: snapshotClosedIdle; ClosedIsland { active: false } }
        Backdrop { id: snapshotClosedActive; ClosedIsland { active: false; claudeCount: 3; codexCount: 2 } }
        Backdrop { id: snapshotClosedNotchIdle; ClosedIsland { active: false; notchGap: 185 } }
        Backdrop { id: snapshotClosedNotchActive; ClosedIsland { active: false; notchGap: 185; claudeCount: 3; codexCount: 2 } }
    }

    IslandMotion {
        id: motion
        reduced: root.reducedMotion
        onSettled: {
            // On X11 an immediate resize and mask change can leave the old
            // pixmap on the desktop. Submit the compact frame first. The
            // artwork and its input region still change without animation.
            if (root.reducedMotion && controller.surfaceMode === "x11-positioned"
                    && root.visible && !root.panelPresented && root.noTrayFallback
                    && root.reservedHeight > root.preferredWindowContentHeight)
                root.shrinkAfterFrame = true
            else
                root.settlePanel()
        }
    }

    onFrameSwapped: {
        if (shrinkAfterFrame)
            settlePanel()
    }

    // Prepare the likely next destination off the click path. Discard the
    // outgoing page after the crossfade so its editor contents never become
    // a cache. Any preloaded page is a fresh, disabled instance.
    component PageLoader: Loader {
        id: page
        required property string route
        readonly property bool current: route === root.selectedSurface
        readonly property bool upcoming: root.selectedSurface === "menu"
            ? route === root.previousPage : route === "menu"
        property bool prepared: false
        visible: current || opacity > 0
        active: current || opacity > 0 || (prepared && upcoming && root.panelPresented)
        asynchronous: !current
        onCurrentChanged: prepared = false
        Timer {
            interval: 150
            running: !page.active && page.upcoming && !motion.moving && root.panelPresented
                && !controller.snapshotMode && !controller.smokeMode
            onTriggered: page.prepared = true
        }
        enabled: current && root.semanticOpen
        focus: enabled
        width: root.pageWidth(route)
        height: Math.max(1, root.expandedPreferredContentHeight() - expandedHeader.height - root.bottomInset)
        x: (parent.width - width) / 2
        opacity: current ? 1 : 0
        transformOrigin: Item.Top
        scale: Math.min(1, parent.width / width, motion.reveal < 1 ? parent.height / height : 1)
        transform: Translate {
            x: (page.route === "menu" ? 9 : -9) * (1 - page.opacity)
        }
        Behavior on opacity {
            enabled: !root.reducedMotion && root.semanticOpen
            NumberAnimation { duration: 130; easing.type: Easing.InOutCubic }
        }
        Connections {
            target: page.item
            ignoreUnknownSignals: true
            function onDispatchRequested(action, payloadJson) {
                if (page.current)
                    root.routeDispatch(action, payloadJson)
            }
        }
    }

    Item {
        id: snapshotTarget
        anchors.fill: parent

        // The neutral backdrop makes the notch outline visible in exported
        // images. The live desktop stays transparent.
        Rectangle { anchors.fill: parent; visible: controller.snapshotMode; color: "#3a3a3a" }

        Item {
            id: silhouette
            objectName: "island-silhouette"
            width: motion.panelWidth
            height: motion.panelHeight
            x: (parent.width - width) / 2
            readonly property real topRadius: 6 + 13 * motion.reveal
            readonly property real bottomRadius: 14 + 10 * motion.reveal

            // Concentric falloff works on the Qt software renderer, too.
            Repeater {
                model: root.shadowDepth
                NotchShape {
                    required property int index
                    anchors.horizontalCenter: parent.horizontalCenter
                    width: parent.width
                    height: parent.height + index + 1
                    topRadius: silhouette.topRadius - index - 1
                    bottomRadius: silhouette.bottomRadius + index + 1
                    opacity: (0.23 - index * 0.039) * motion.reveal
                }
            }
            NotchShape {
                anchors.fill: parent
                topRadius: silhouette.topRadius
                bottomRadius: silhouette.bottomRadius
            }

            HoverHandler {
                id: islandPointer
                blocking: false
                onHoveredChanged: root.hoverChanged()
            }
            // A passive grab observes a press without swallowing it from a
            // TextField, menu, flickable or button that actually handles it.
            TapHandler {
                id: insidePress
                acceptedButtons: Qt.LeftButton | Qt.RightButton
                onPressedChanged: {
                    if (pressed)
                        root.pinIsland()
                }
            }

            ClosedIsland {
                id: compactIsland
                objectName: "compact-closed-island"
                anchors.horizontalCenter: parent.horizontalCenter
                anchors.top: parent.top
                opacity: Math.max(0, 1 - 4 * motion.reveal)
                visible: opacity > 0
                active: visible && !root.reducedMotion
                framed: false
                claudeCount: root.providerCount("claude")
                codexCount: root.providerCount("codex")
                grokCount: root.providerCount("grok")
                geminiCount: root.providerCount("gemini")
                offline: root.uiState.lifecycle === "offline" || root.uiState.lifecycle === "fatal"
            }

            Item {
                id: expandedHeader
                anchors.top: parent.top
                width: parent.width
                height: IslandTheme.headerHeight

                CrabIcon {
                    id: headerCrab
                    size: 14
                    anchors.verticalCenter: parent.verticalCenter
                    x: root.sideInset + 8
                    opacity: Math.min(1, 4 * motion.reveal)
                    frozen: true
                }
                // The notch is a separate target from the menu glyph. A
                // second click can immediately reverse a closing animation.
                MouseArea {
                    anchors.horizontalCenter: parent.horizontalCenter
                    width: root.semanticOpen ? Math.min(204, parent.width - 88) : parent.width
                    height: parent.height
                    cursorShape: Qt.PointingHandCursor
                    onClicked: {
                        if (root.semanticOpen)
                            root.requestClose()
                        else
                            root.requestOpen("click")
                    }
                }
                AbstractButton {
                    id: menuButton
                    objectName: "island-menu-button"
                    anchors.verticalCenter: parent.verticalCenter
                    anchors.right: parent.right
                    anchors.rightMargin: root.sideInset - 4
                    width: 30
                    height: 28
                    enabled: root.semanticOpen
                    opacity: Math.min(1, Math.max(0, (motion.reveal - 0.45) * 2.5))
                    hoverEnabled: true
                    focusPolicy: Qt.StrongFocus
                    Accessible.name: root.selectedSurface === "menu" ? qsTr("Back") : qsTr("Menu")
                    Accessible.description: root.connectionLabel()
                    onClicked: root.toggleMenu()
                    background: Rectangle {
                        radius: 8
                        color: menuButton.down ? "#2effffff" : menuButton.hovered ? "#19ffffff" : "transparent"
                        border.width: menuButton.visualFocus ? 1 : 0
                        border.color: IslandTheme.focus
                    }
                    contentItem: Item {
                        id: menuGlyph
                        property real cross: root.selectedSurface === "menu" ? 1 : 0
                        Behavior on cross {
                            enabled: !root.reducedMotion
                            NumberAnimation { duration: 130; easing.type: Easing.InOutCubic }
                        }
                        scale: menuButton.down ? 0.88 : 1
                        Behavior on scale {
                            enabled: !root.reducedMotion
                            NumberAnimation { duration: 75; easing.type: Easing.OutCubic }
                        }
                        Repeater {
                            model: 3
                            Rectangle {
                                required property int index
                                width: 12
                                height: 1.4
                                radius: 0.7
                                color: menuButton.hovered || menuButton.visualFocus ? "#f2ffffff" : "#80ffffff"
                                anchors.centerIn: parent
                                anchors.verticalCenterOffset: (index - 1) * 3.8 * (1 - menuGlyph.cross)
                                rotation: (index - 1) * 45 * menuGlyph.cross
                                opacity: index === 1 ? 1 - menuGlyph.cross : 1
                                antialiasing: true
                            }
                        }
                    }
                    HoverHandler { cursorShape: Qt.PointingHandCursor }
                }
            }

            Item {
                id: productionBody
                anchors.top: expandedHeader.bottom
                anchors.horizontalCenter: parent.horizontalCenter
                width: Math.max(0, parent.width - 2 * root.sideInset)
                height: Math.max(0, parent.height - expandedHeader.height - root.bottomInset)
                clip: true
                // Keep layout measurable at zero opacity. Hiding the parent
                // changes child visible bindings and causes a second resize
                // partway through the next reveal.
                enabled: root.semanticOpen
                opacity: Math.min(1, Math.max(0, (motion.reveal - 0.45) / 0.49))
                // Scale the contents, never the notch outline or the window.
                // A small settle echoes the macOS spring without overshoot
                // beyond the shell, including when an intent reverses.
                transformOrigin: Item.Top
                scale: 1 - 0.058 * (1 - motion.reveal) * Math.cos(Math.PI * motion.reveal)
                PageLoader { id: usageLoader; route: "usage"; sourceComponent: usageComponent }
                PageLoader { id: statsLoader; route: "statistics"; sourceComponent: statisticsComponent }
                PageLoader { id: menuLoader; route: "menu"; sourceComponent: menuComponent }
            }
        }
    }

    Component {
        id: usageComponent
        Usage {
            uiState: root.uiState
            triageHost: root
            snapshotMode: controller.snapshotMode
            codingController: controller
            showTokenExpiry: controller.showTokenExpiry
            advancedVisible: controller.snapshotMode
                && root.snapshotIndex >= 0
                && root.snapshotSurfaces[root.snapshotIndex] === "usage-advanced"
        }
    }

    Component {
        id: statisticsComponent
        Statistics {
            uiState: root.uiState
            snapshotMode: controller.snapshotMode
            advancedVisible: controller.snapshotMode
                && root.snapshotIndex >= 0
                && root.snapshotSurfaces[root.snapshotIndex] === "statistics-advanced"
            receiptSnapshotMode: controller.snapshotMode
                && root.snapshotIndex >= 0
                && root.snapshotSurfaces[root.snapshotIndex] === "receipts"
        }
    }

    Component {
        id: menuComponent
        Menu {
            uiState: root.uiState
            showTokenExpiry: controller.showTokenExpiry
            onTokenExpiryRequested: function(enabled) { controller.saveTokenExpiry(enabled) }
            surfaceMode: controller.surfaceMode
            autostartEnabled: controller.autostartEnabled
            advancedVisible: controller.snapshotMode
                && root.snapshotIndex >= 0
                && root.snapshotSurfaces[root.snapshotIndex] === "menu-advanced"
        }
    }

    Timer {
        interval: 10000
        running: !controller.smokeMode && !controller.snapshotMode
        repeat: true
        onTriggered: {
            root.publishScreenInventory()
            root.publishDesktopCapabilities()
            if (root.automaticPollAllowed())
                root.routeDispatch("dashboard_poll", { "source": "poll" })
        }
    }

    Timer {
        id: trayFallbackTimer
        interval: 250
        repeat: false
        onTriggered: root.synchronizeTrayFallback(root.trayAvailable)
    }

    Timer {
        id: startupBootCloseTimer
        interval: 1000
        repeat: false
        onTriggered: {
            if (!root.blocksAutoClose)
                root.routeDispatch("boot_close_elapsed", {
                    "tray_available": root.trayAvailable && !root.noTrayFallback
                })
        }
    }

    Timer {
        id: snapshotCaptureTimer
        interval: 160
        repeat: false
        onTriggered: root.captureSnapshotSurface()
    }

    Timer {
        interval: 20000
        running: controller.snapshotMode
        repeat: false
        onTriggered: root.failSnapshot(qsTr("Snapshot run timed out"))
    }

    Timer {
        id: compactHoverOpenTimer
        interval: root.hoverOpenDelay
        onTriggered: {
            if (!root.semanticOpen && islandPointer.hovered && !root.blocked && !root.waitForExit)
                root.requestOpen("hover")
        }
    }

    Timer {
        id: leaveCloseTimer
        interval: root.leaveCloseDelay
        onTriggered: {
            if (root.hoverOpened && !islandPointer.hovered && !root.blocksAutoClose)
                root.requestClose()
        }
    }

    Timer {
        id: metricsTimer
        interval: 0
        onTriggered: root.dispatchPreferredWindowMetrics()
    }

    Timer {
        id: focusLossCloseTimer
        interval: 100
        onTriggered: {
            if (root.semanticOpen && !root.active && !root.focusedEditor
                    && !root.blocksAutoClose)
                root.requestClose()
        }
    }

    Shortcut {
        sequence: "Escape"
        context: Qt.ApplicationShortcut
        enabled: root.semanticOpen && !root.blocked
        onActivated: {
            if (root.editing)
                expandedHeader.forceActiveFocus()
            else
                root.requestClose()
        }
    }

    Shortcut {
        sequence: "Ctrl+,"
        enabled: root.semanticOpen && !root.blocked
        onActivated: root.toggleMenu()
    }

    Shortcut {
        sequence: "Ctrl+1"
        enabled: root.semanticOpen && !root.blocked
        onActivated: root.selectSurface("usage")
    }

    Shortcut {
        sequence: "Ctrl+2"
        enabled: root.semanticOpen && !root.blocked
        onActivated: root.selectSurface("statistics")
    }

    Timer {
        interval: 400
        running: controller.smokeMode
        repeat: false
        onTriggered: {
            root.quitRequested = true
            controller.exitHeadless(0)
        }
    }

    Component.onCompleted: {
        publishScreenInventory()
        publishDesktopCapabilities()
        applySelectedScreen()
        // A smoke run proves that the native/QML shell can load. It must not
        // start daemon or dashboard worker threads that can race Qt teardown
        // when the short-lived offscreen process exits.
        if (!controller.snapshotMode && !controller.smokeMode)
            controller.dispatch("app_started", "{}")
    }

    onUiStateChanged: {
        applySelectedScreen()
        metricsTimer.restart()
    }

    onSelectedSurfaceChanged: {
        if (selectedSurface !== "menu")
            previousPage = selectedSurface
        metricsTimer.restart()
    }
    onBlockedChanged: {
        if (blocked)
            pinIsland()
    }
    onYieldingToPickerChanged: {
        focusLossCloseTimer.stop()
        if (yieldingToPicker) {
            pinIsland()
        } else if (semanticOpen) {
            Qt.callLater(function() {
                if (root.semanticOpen && !root.yieldingToPicker)
                    root.requestActivate()
            })
        }
    }
    onWidthChanged: {
        if (surfaceConfigured && controller.surfaceMode === "x11-positioned")
            applySelectedScreen()
    }
    onPreferredWindowWidthChanged: metricsTimer.restart()
    onPreferredWindowContentHeightChanged: metricsTimer.restart()

    onSurfaceConfiguredChanged: {
        if (surfaceConfigured) {
            // Kirigami 6.13 clears size bindings on completion. The native
            // shell sets surfaceConfigured after that, before opening the island.
            root.width = Qt.binding(() => Math.max(root.backingWidth, root.reservedWidth, root.finiteMetric(root.windowState.width, 260)))
            root.height = Qt.binding(() => Math.max(root.reservedHeight, root.finiteMetric(root.windowState.content_height, 44)))
            applySelectedScreen()
            metricsTimer.restart()
            if (controller.snapshotMode)
                beginSnapshotRun()
            else
                beginStartupPresentation()
        }
    }

    onSemanticOpenChanged: {
        metricsTimer.restart()
        focusLossCloseTimer.stop()
        leaveCloseTimer.stop()
        compactHoverOpenTimer.stop()
        focusedEditor = false
        if (semanticOpen) {
            publishScreenInventory()
            applySelectedScreen()
            Qt.callLater(function() {
                if (root.semanticOpen && !root.hoverOpened && !controller.snapshotMode) {
                    root.raise()
                    root.requestActivate()
                }
            })
        }
    }

    onEditingChanged: {
        // A blur clears activeFocusItem before activeChanged on some Qt
        // platforms. Remember the last active editor across that event.
        Qt.callLater(function() {
            if (root.active)
                root.focusedEditor = root.editing
        })
    }

    onActiveChanged: {
        if (active) {
            focusedEditor = editing
            focusLossCloseTimer.stop()
        } else if (semanticOpen && !blocked && !focusedEditor) {
            focusLossCloseTimer.restart()
        }
    }

    onClosing: function(close) {
        if (!root.quitRequested) {
            close.accepted = false
            root.requestClose()
        }
    }
}
