import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.CheckBox {
    id: control

    implicitHeight: IslandTheme.controlHeight
    leftPadding: 0
    rightPadding: 0
    topPadding: 0
    bottomPadding: 0
    spacing: IslandTheme.spaceSm
    hoverEnabled: true
    focusPolicy: Qt.StrongFocus
    opacity: enabled ? 1 : 0.5

    indicator: Rectangle {
        implicitWidth: 15
        implicitHeight: 15
        y: (control.height - height) / 2
        radius: 4
        color: control.checked ? IslandTheme.blue
            : control.hovered ? IslandTheme.surfaceRaised : IslandTheme.field
        border.color: control.visualFocus ? IslandTheme.focus : IslandTheme.borderStrong
        border.width: control.visualFocus ? 2 : 1
        Behavior on color {
            ColorAnimation { duration: IslandTheme.motion(control, IslandTheme.hoverDuration) }
        }
        IslandIcon {
            anchors.centerIn: parent
            name: "check"
            color: "#ffffff"
            size: 12
            weight: 2
            scale: control.checked ? 1 : 0
            Behavior on scale {
                NumberAnimation {
                    duration: IslandTheme.motion(control, IslandTheme.hoverDuration)
                    easing.type: Easing.OutCubic
                }
            }
        }
    }

    contentItem: Text {
        text: control.text
        textFormat: Text.PlainText
        color: IslandTheme.secondaryText
        font.family: IslandTheme.fontFamily
        font.pixelSize: 11
        verticalAlignment: Text.AlignVCenter
        leftPadding: control.indicator.width + control.spacing
        elide: Text.ElideRight
    }
}
