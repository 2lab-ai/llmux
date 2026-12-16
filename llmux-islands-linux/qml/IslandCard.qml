import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.Control {
    id: control

    property color fillColor: hovered ? IslandTheme.surfaceHover : IslandTheme.surface
    property color strokeColor: "transparent"
    property int cornerRadius: IslandTheme.cardRadius
    property bool interactive: false

    padding: IslandTheme.cardPadding
    hoverEnabled: interactive
    palette.text: IslandTheme.primaryText
    palette.windowText: IslandTheme.primaryText
    font.family: IslandTheme.fontFamily
    font.pixelSize: 12

    background: Rectangle {
        color: control.fillColor
        radius: control.cornerRadius
        border.color: control.strokeColor
        border.width: 1
        Behavior on color {
            enabled: control.interactive
            ColorAnimation { duration: IslandTheme.motion(control, IslandTheme.hoverDuration) }
        }
    }
}
