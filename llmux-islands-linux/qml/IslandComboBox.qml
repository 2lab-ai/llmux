pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Basic as Basic

// The KDE ComboBox requires a TextField. This selector has a custom Text label.
Basic.ComboBox {
    id: control

    property bool inlinePicker: false
    implicitHeight: IslandTheme.controlHeight
    leftPadding: IslandTheme.controlPaddingX
    rightPadding: 24
    topPadding: 0
    bottomPadding: 0
    focusPolicy: Qt.StrongFocus
    hoverEnabled: true
    font.family: IslandTheme.fontFamily
    font.pixelSize: inlinePicker ? 11 : 12
    palette.text: IslandTheme.primaryText
    palette.buttonText: IslandTheme.primaryText
    opacity: enabled ? 1 : 0.55
    Accessible.name: displayText

    delegate: IslandItemDelegate {
        required property int index
        width: control.popup.availableWidth
        text: control.textAt(index)
        highlighted: control.highlightedIndex === index
        selected: control.currentIndex === index
    }

    contentItem: Text {
        text: control.displayText
        textFormat: Text.PlainText
        color: control.inlinePicker && !control.hovered
            ? IslandTheme.tertiaryText : IslandTheme.primaryText
        font: control.font
        horizontalAlignment: control.inlinePicker ? Text.AlignRight : Text.AlignLeft
        verticalAlignment: Text.AlignVCenter
        elide: Text.ElideRight
    }

    indicator: IslandIcon {
        x: control.width - width - 8
        y: (control.height - height) / 2
        name: "chevron-down"
        size: 11
        weight: 1.7
        color: control.hovered ? IslandTheme.primaryText : IslandTheme.tertiaryText
        rotation: control.popup.visible ? 180 : 0
        Behavior on rotation {
            NumberAnimation {
                duration: IslandTheme.motion(control, IslandTheme.slideDuration)
                easing.type: Easing.OutCubic
            }
        }
    }

    background: Rectangle {
        radius: IslandTheme.controlRadius
        color: control.down ? IslandTheme.surfaceRaised : control.hovered ? IslandTheme.surfaceHover
            : control.inlinePicker ? "transparent" : IslandTheme.field
        border.color: IslandTheme.focus
        border.width: control.visualFocus ? 1 : 0
        Behavior on color {
            ColorAnimation { duration: IslandTheme.motion(control, IslandTheme.hoverDuration) }
        }
    }

    popup: Basic.Popup {
        y: control.height + 3
        x: control.inlinePicker ? control.width - width : 0
        width: control.inlinePicker ? Math.max(control.width, 180) : control.width
        implicitHeight: contentItem.implicitHeight + topPadding + bottomPadding
        margins: 8
        padding: 4
        closePolicy: Popup.CloseOnEscape | Popup.CloseOnPressOutsideParent
        contentItem: ListView {
            clip: true
            implicitHeight: Math.min(contentHeight, 256)
            model: control.popup.visible ? control.delegateModel : null
            currentIndex: control.highlightedIndex
            boundsBehavior: Flickable.StopAtBounds
            ScrollIndicator.vertical: Basic.ScrollIndicator {}
        }
        background: Rectangle {
            color: IslandTheme.popover
            radius: 9
            border.color: IslandTheme.borderStrong
        }
        enter: Transition {
            NumberAnimation {
                property: "opacity"
                from: 0
                to: 1
                duration: IslandTheme.motion(control, IslandTheme.hoverDuration)
                easing.type: Easing.OutCubic
            }
        }
    }
}
