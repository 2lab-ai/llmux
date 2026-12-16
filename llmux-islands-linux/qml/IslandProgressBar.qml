import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.ProgressBar {
    id: control
    property color accentColor: IslandTheme.green

    padding: 0
    implicitHeight: 5
    background: Rectangle {
        implicitHeight: 5
        radius: height / 2
        color: IslandTheme.surfaceRaised
    }

    contentItem: Item {
        clip: true
        Rectangle {
            width: control.indeterminate ? 0 : control.visualPosition * parent.width
            height: parent.height
            radius: height / 2
            color: control.accentColor
        }
    }
}
