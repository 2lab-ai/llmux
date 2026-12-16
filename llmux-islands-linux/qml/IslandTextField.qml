import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.TextField {
    id: control

    implicitHeight: IslandTheme.controlHeight
    leftPadding: IslandTheme.controlPaddingX
    rightPadding: IslandTheme.controlPaddingX
    topPadding: 0
    bottomPadding: 0
    verticalAlignment: TextInput.AlignVCenter
    color: enabled ? IslandTheme.primaryText : IslandTheme.disabledText
    selectionColor: IslandTheme.blue
    selectedTextColor: "#ffffff"
    placeholderTextColor: IslandTheme.tertiaryText
    font.family: IslandTheme.fontFamily
    font.pixelSize: 12
    palette.text: IslandTheme.primaryText
    hoverEnabled: true
    selectByMouse: true

    background: Rectangle {
        radius: IslandTheme.controlRadius
        color: control.hovered ? IslandTheme.surfaceHover : IslandTheme.field
        border.color: control.activeFocus ? IslandTheme.focus : "transparent"
        border.width: 1
        Behavior on border.color {
            ColorAnimation { duration: IslandTheme.motion(control, IslandTheme.hoverDuration) }
        }
    }
}
