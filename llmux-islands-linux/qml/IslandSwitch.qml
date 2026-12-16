import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.Switch {
    id: control

    implicitHeight: IslandTheme.controlHeight
    implicitWidth: indicator.width + (text ? spacing + implicitContentWidth : 0)
    leftPadding: 0
    rightPadding: 0
    topPadding: 0
    bottomPadding: 0
    spacing: IslandTheme.spaceSm
    hoverEnabled: true
    focusPolicy: Qt.StrongFocus
    opacity: enabled ? 1 : 0.5

    indicator: Rectangle {
        implicitWidth: 32
        implicitHeight: 19
        y: (control.height - height) / 2
        radius: height / 2
        color: control.checked ? IslandTheme.green
            : control.hovered ? "#525255" : "#434345"
        border.color: IslandTheme.focus
        border.width: control.visualFocus ? 2 : 0
        Behavior on color {
            ColorAnimation { duration: IslandTheme.motion(control, IslandTheme.hoverDuration) }
        }

        Rectangle {
            width: control.down ? 17 : 15
            height: 15
            radius: height / 2
            y: 2
            x: 2 + control.visualPosition * (parent.width - width - 4)
            color: "#ffffff"
            Behavior on width {
                NumberAnimation { duration: IslandTheme.motion(control, IslandTheme.pressDuration) }
            }
            Behavior on x {
                enabled: !control.down
                NumberAnimation {
                    duration: IslandTheme.motion(control, IslandTheme.slideDuration)
                    easing.type: Easing.OutCubic
                }
            }
        }
    }

    contentItem: Text {
        text: control.text
        textFormat: Text.PlainText
        color: IslandTheme.primaryText
        font.family: IslandTheme.fontFamily
        font.pixelSize: 12
        verticalAlignment: Text.AlignVCenter
        leftPadding: control.indicator.width + control.spacing
        elide: Text.ElideRight
    }
}
