pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Qt.labs.platform as Platform

Rectangle {
    id: launcher
    required property var bridge
    required property bool remote
    required property bool online
    required property bool snapshotMode
    required property var workspace
    property bool reducedMotion: false
    readonly property bool stacked: width < 380
    readonly property bool choosingFolder: picker.visible
    property string client: workspace ? workspace.codingClient : "claude"
    property url project: workspace ? workspace.codingProject : ""
    property string feedback: ""
    readonly property string missing: snapshotMode || !bridge || remote || !online
                                      ? "" : bridge.codingAction("check", client, project)
    readonly property bool needsInstall: missing === "llmux" || missing === "claude" || missing === "codex"
    readonly property bool hasFolder: project.toString().length > 0
    readonly property bool canChoose: !snapshotMode && !remote && online && !!bridge && !bridge.codingBusy
    readonly property string projectTitle: {
        if (!hasFolder)
            return qsTr("Choose project folder")
        const parts = project.toString().replace(/\/+$/, "").split("/")
        try {
            return parts.length < 4 ? "/" : decodeURIComponent(parts[parts.length - 1])
        } catch (error) {
            return qsTr("Selected folder")
        }
    }
    readonly property string hint: {
        if (remote)
            return qsTr("Use llmux run on your computer for remote connections.")
        if (needsInstall)
            return qsTr("Install %1 to continue.").arg(missing === "claude"
                ? "Claude Code" : missing === "codex" ? "Codex" : "llmux")
        if (missing === "terminal")
            return qsTr("No supported terminal found. Copy the command instead.")
        if (missing)
            return missing
        return qsTr("Opens your chosen app through llmux.")
    }
    objectName: "start-coding"
    implicitHeight: rows.implicitHeight + 28
    radius: 14
    color: "#101010"

    function perform(operation) {
        if (!canChoose)
            return
        feedback = bridge.codingAction(operation, client, project)
        clearFeedback.restart()
    }
    onRemoteChanged: if (remote && workspace) workspace.codingProject = ""
    onClientChanged: feedback = ""

    Connections {
        target: launcher.bridge
        function onCodingFinished(message) {
            launcher.feedback = message
            clearFeedback.restart()
        }
    }

    Timer {
        id: clearFeedback
        interval: 5000
        onTriggered: launcher.feedback = ""
    }
    Timer { id: launchGuard; interval: 900 }
    Platform.FolderDialog {
        id: picker
        title: qsTr("Choose project folder")
        acceptLabel: qsTr("Choose project")
        onAccepted: {
            if (launcher.canChoose) {
                if (launcher.workspace)
                    launcher.workspace.codingProject = folder
                else
                    launcher.project = folder
                launcher.feedback = ""
            }
        }
    }

    component CodingButton: AbstractButton {
        id: action
        property bool folder: false
        property bool prominent: false
        implicitHeight: 24
        implicitWidth: title.implicitWidth + 24
        hoverEnabled: true
        leftPadding: folder ? 14 : 8
        rightPadding: 8
        topPadding: 0
        bottomPadding: 0
        scale: down ? 0.976 : 1
        Behavior on scale {
            enabled: !launcher.reducedMotion
            NumberAnimation { duration: 85; easing.type: Easing.OutCubic }
        }
        contentItem: RowLayout {
            spacing: 10
            IslandIcon {
                visible: action.folder
                name: "folder"
                size: 15
                color: "#dadada"
                Layout.alignment: Qt.AlignVCenter
            }
            Text {
                id: title
                Layout.fillWidth: true
                text: action.text
                textFormat: Text.PlainText
                font.family: IslandTheme.fontFamily
                font.pixelSize: 13
                font.weight: Font.DemiBold
                font.letterSpacing: -0.25
                fontSizeMode: Text.HorizontalFit
                minimumPixelSize: 11
                horizontalAlignment: action.folder ? Text.AlignLeft : Text.AlignHCenter
                verticalAlignment: Text.AlignVCenter
                elide: Text.ElideMiddle
                color: action.enabled ? "#f5f5f5" : action.prominent ? "#abc1ae" : "#888888"
            }
        }
        background: Rectangle {
            radius: 6
            border.color: action.visualFocus ? IslandTheme.blue : "transparent"
            border.width: 2
            color: action.prominent
                ? !action.enabled ? "#355f3c" : action.down ? "#317742" : action.hovered ? "#52b268" : "#469d56"
                : !action.enabled ? "#333333" : action.down ? "#383838" : action.hovered ? "#636363" : "#505050"
            Behavior on color {
                enabled: !launcher.reducedMotion
                ColorAnimation { duration: 90 }
            }
        }
    }

    Column {
        id: rows
        x: 14
        y: 14
        width: Math.max(0, parent.width - 28)
        spacing: 10

        RowLayout {
            width: parent.width
            height: 17
            Text {
                text: qsTr("Start coding")
                color: "#f7f7f7"
                font.family: IslandTheme.fontFamily
                font.pixelSize: 14
                font.weight: IslandTheme.fontFamily === "Inter" ? Font.DemiBold : Font.Bold
                font.letterSpacing: -0.25
            }
            Text {
                Layout.fillWidth: true
                horizontalAlignment: Text.AlignRight
                text: qsTr("Your project. Your AI tools.")
                visible: launcher.width >= 315
                color: "#969696"
                font.family: IslandTheme.fontFamily
                font.pixelSize: 11
                elide: Text.ElideRight
            }
        }
        RowLayout {
            width: parent.width
            height: 24
            spacing: 9
            Text {
                text: qsTr("Coding app")
                visible: launcher.width >= 332
                color: "#f3f3f3"
                font.family: IslandTheme.fontFamily
                font.pixelSize: 13
                font.weight: Font.DemiBold
                font.letterSpacing: -0.2
            }
            Rectangle {
                id: selector
                objectName: "coding-client"
                implicitWidth: 196
                implicitHeight: 24
                Layout.fillWidth: launcher.width < 332
                Layout.minimumWidth: 0
                Accessible.name: qsTr("Coding app")
                color: "#2b2b2b"
                radius: 6
                Rectangle {
                    width: parent.width / 2
                    height: parent.height
                    x: launcher.client === "claude" ? 0 : width
                    radius: 6
                    color: "#0a80ff"
                    Behavior on x {
                        enabled: !launcher.reducedMotion
                        NumberAnimation { duration: 135; easing.type: Easing.OutCubic }
                    }
                }
                Row {
                    anchors.fill: parent
                    Repeater {
                        model: ["claude", "codex"]
                        delegate: AbstractButton {
                            id: clientChoice
                            required property string modelData
                            width: selector.width / 2
                            height: selector.height
                            checked: modelData === launcher.client
                            enabled: !launcher.bridge || !launcher.bridge.codingBusy
                            hoverEnabled: true
                            onClicked: {
                                if (launcher.workspace)
                                    launcher.workspace.codingClient = modelData
                                else
                                    launcher.client = modelData
                            }
                            text: modelData === "claude" ? qsTr("Claude Code") : qsTr("Codex")
                            background: Rectangle {
                                color: clientChoice.down ? "#30000000"
                                    : clientChoice.hovered ? "#14ffffff" : "transparent"
                                radius: 6
                                border.width: clientChoice.visualFocus ? 1 : 0
                                border.color: "white"
                            }
                            contentItem: Text {
                                text: clientChoice.text
                                color: clientChoice.checked ? "white" : "#dfdfdf"
                                font.family: IslandTheme.fontFamily
                                font.weight: IslandTheme.fontFamily === "Inter" ? Font.DemiBold : Font.Bold
                                font.pixelSize: 13
                                font.letterSpacing: -0.25
                                fontSizeMode: Text.HorizontalFit
                                minimumPixelSize: 11
                                horizontalAlignment: Text.AlignHCenter
                                verticalAlignment: Text.AlignVCenter
                                elide: Text.ElideRight
                            }
                        }
                    }
                }
            }
            Item { Layout.fillWidth: true; visible: launcher.width >= 332 }
        }
        GridLayout {
            width: parent.width
            columns: launcher.stacked ? 1 : 2
            columnSpacing: 8
            rowSpacing: 7
            CodingButton {
                objectName: "choose-project"
                Layout.fillWidth: true
                Layout.minimumWidth: 50
                folder: true
                text: launcher.projectTitle
                enabled: launcher.canChoose || launcher.snapshotMode
                onClicked: if (launcher.canChoose) picker.open()
                Accessible.name: qsTr("Choose project folder")
            }
            CodingButton {
                objectName: "open-terminal"
                Layout.preferredWidth: Math.max(126, implicitWidth)
                Layout.fillWidth: launcher.stacked
                prominent: true
                text: launchGuard.running ? qsTr("Opening…") : qsTr("Open in Terminal")
                enabled: launcher.canChoose && launcher.hasFolder && !launcher.missing && !launchGuard.running
                onClicked: {
                    launchGuard.restart()
                    launcher.perform("launch")
                }
            }
        }
        GridLayout {
            width: parent.width
            columns: launcher.stacked ? 1 : 2
            columnSpacing: 8
            rowSpacing: 7
            Text {
                id: hintLabel
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                text: launcher.feedback || launcher.hint
                textFormat: Text.PlainText
                font.family: IslandTheme.fontFamily
                font.pixelSize: 11
                color: launcher.feedback ? "#dddddd" : "#979797"
                wrapMode: Text.Wrap
            }
            CodingButton {
                visible: !launcher.remote
                objectName: "copy-command"
                Layout.preferredWidth: Math.max(launcher.needsInstall ? 156 : 119, implicitWidth)
                Layout.fillWidth: launcher.stacked
                text: launcher.needsInstall ? qsTr("Copy install command") : qsTr("Copy command")
                enabled: launcher.canChoose && (launcher.needsInstall
                    || (launcher.hasFolder && (!launcher.missing || launcher.missing === "terminal")))
                onClicked: launcher.perform(launcher.needsInstall ? "install" : "copy")
            }
        }
    }
}
