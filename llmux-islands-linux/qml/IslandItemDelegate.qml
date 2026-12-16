import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.ItemDelegate {
    id: control

    property bool selected: false
    implicitHeight: IslandTheme.controlHeight
    leftPadding: IslandTheme.controlPaddingX
    rightPadding: selected ? 24 : IslandTheme.controlPaddingX
    topPadding: 0
    bottomPadding: 0
    hoverEnabled: true

    contentItem: Text {
        text: control.text
        textFormat: Text.PlainText
        color: IslandTheme.primaryText
        font.family: IslandTheme.fontFamily
        font.pixelSize: 12
        verticalAlignment: Text.AlignVCenter
        elide: Text.ElideRight
    }

    background: Rectangle {
        color: control.highlighted || control.hovered ? IslandTheme.blue : "transparent"
        radius: IslandTheme.controlRadius
        border.color: IslandTheme.focus
        border.width: control.visualFocus ? 1 : 0
        IslandIcon {
            visible: control.selected
            anchors.right: parent.right
            anchors.rightMargin: 7
            anchors.verticalCenter: parent.verticalCenter
            name: "check"
            size: 12
            color: IslandTheme.primaryText
        }
    }
}
