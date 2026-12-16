import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.TextArea {
    id: control

    textFormat: TextEdit.PlainText
    leftPadding: IslandTheme.controlPaddingX
    rightPadding: IslandTheme.controlPaddingX
    topPadding: 7
    bottomPadding: 7
    color: IslandTheme.primaryText
    selectionColor: IslandTheme.blue
    selectedTextColor: "#ffffff"
    placeholderTextColor: IslandTheme.tertiaryText
    font.family: IslandTheme.fontFamily
    font.pixelSize: 12
    selectByMouse: true
    clip: true

    background: Rectangle {
        radius: IslandTheme.controlRadius
        color: IslandTheme.field
        border.color: control.activeFocus ? IslandTheme.focus : "transparent"
        border.width: 1
        Behavior on border.color {
            ColorAnimation { duration: IslandTheme.motion(control, IslandTheme.hoverDuration) }
        }
    }
}
