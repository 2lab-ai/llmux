import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Basic as Basic
import QtQuick.Layouts

Basic.Button {
    id: control

    property color accentColor: IslandTheme.blue
    property bool destructive: false
    readonly property bool selected: highlighted || checked
    readonly property color ink: !enabled ? IslandTheme.disabledText
        : destructive ? IslandTheme.red : IslandTheme.primaryText
    readonly property bool hasIcon: icon.name.length > 0 || icon.source.toString().length > 0

    implicitHeight: IslandTheme.controlHeight
    implicitWidth: Math.max(implicitContentWidth + leftPadding + rightPadding, implicitHeight)
    leftPadding: display === AbstractButton.IconOnly ? 0 : IslandTheme.controlPaddingX
    rightPadding: leftPadding
    topPadding: 0
    bottomPadding: 0
    hoverEnabled: true
    focusPolicy: Qt.StrongFocus
    font.family: IslandTheme.fontFamily
    font.pixelSize: 12
    font.weight: Font.DemiBold
    scale: down ? 0.955 : 1
    Behavior on scale {
        NumberAnimation {
            duration: IslandTheme.motion(control, control.down ? IslandTheme.pressDuration : IslandTheme.hoverDuration)
            easing.type: Easing.OutCubic
        }
    }

    contentItem: RowLayout {
        spacing: control.display === AbstractButton.IconOnly ? 0 : IslandTheme.iconTextGap

        IslandIcon {
            visible: control.display !== AbstractButton.TextOnly
                && control.hasIcon && control.icon.source.toString().length === 0
            name: control.icon.name
            size: control.icon.width > 0 && control.icon.width < 18 ? control.icon.width : 14
            color: control.ink
            Layout.fillWidth: control.display === AbstractButton.IconOnly
            Layout.alignment: Qt.AlignCenter
        }

        Image {
            visible: control.display !== AbstractButton.TextOnly && control.icon.source.toString().length > 0
            source: control.icon.source
            sourceSize: Qt.size(14, 14)
            fillMode: Image.Pad
            Layout.fillWidth: control.display === AbstractButton.IconOnly
            Layout.alignment: Qt.AlignCenter
        }

        Text {
            visible: control.display !== AbstractButton.IconOnly && control.text.length > 0
            text: control.text
            textFormat: Text.PlainText
            color: control.ink
            font: control.font
            horizontalAlignment: Text.AlignHCenter
            verticalAlignment: Text.AlignVCenter
            elide: Text.ElideRight
            Layout.fillWidth: true
            Layout.minimumWidth: 0
            Layout.alignment: Qt.AlignVCenter
        }

    }

    background: Rectangle {
        radius: IslandTheme.controlRadius
        color: control.selected && control.enabled
            ? (control.destructive ? IslandTheme.redTint : control.accentColor)
            : control.down ? IslandTheme.borderStrong
            : control.hovered && control.enabled ? IslandTheme.surfaceRaised
            : control.flat ? "transparent" : IslandTheme.surfaceHover
        Behavior on color {
            ColorAnimation { duration: IslandTheme.motion(control, IslandTheme.hoverDuration) }
        }
        border.width: control.visualFocus ? 2 : 0
        border.color: IslandTheme.focus
    }
}
