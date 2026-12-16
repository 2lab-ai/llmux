import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Basic as Basic

Basic.Dialog {
    id: control

    padding: 16
    palette.window: IslandTheme.popover
    palette.windowText: IslandTheme.primaryText
    palette.text: IslandTheme.primaryText
    palette.button: IslandTheme.surfaceRaised
    palette.buttonText: IslandTheme.primaryText
    palette.base: IslandTheme.field
    palette.highlight: IslandTheme.blue
    palette.highlightedText: "#ffffff"
    font.family: IslandTheme.fontFamily
    font.pixelSize: 12

    background: Rectangle {
        color: IslandTheme.popover
        radius: 14
        border.color: IslandTheme.borderStrong
        border.width: 1
    }
    header: Text {
        visible: control.title.length > 0
        text: control.title
        textFormat: Text.PlainText
        font.family: IslandTheme.fontFamily
        font.pixelSize: IslandTheme.titleSize
        font.weight: Font.DemiBold
        color: IslandTheme.primaryText
        topPadding: 16
        leftPadding: 16
        rightPadding: 16
        elide: Text.ElideRight
    }
    footer: Basic.DialogButtonBox {
        visible: count > 0
        padding: 12
        spacing: IslandTheme.spaceSm
        alignment: Qt.AlignRight
        background: null
        delegate: IslandButton {}
    }
    Overlay.modal: Rectangle { color: "#8c000000" }

    enter: Transition {
        NumberAnimation {
            property: "opacity"
            from: 0
            to: 1
            duration: IslandTheme.motion(control.contentItem, IslandTheme.hoverDuration)
            easing.type: Easing.OutCubic
        }
        NumberAnimation {
            property: "scale"
            from: 0.97
            to: 1
            duration: IslandTheme.motion(control.contentItem, IslandTheme.slideDuration)
            easing.type: Easing.OutCubic
        }
    }
}
