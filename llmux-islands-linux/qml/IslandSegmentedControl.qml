pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls.Basic as Basic
import QtQuick.Layouts

Basic.Control {
    id: control

    property var model: []
    property int currentIndex: 0
    property color selectionColor: Qt.rgba(1, 1, 1, 0.22)
    signal activated(int index)

    implicitHeight: IslandTheme.controlHeight
    padding: IslandTheme.segmentInset
    opacity: enabled ? 1 : 0.5
    readonly property real cellWidth: availableWidth / Math.max(1, buttons.count)

    background: Rectangle {
        color: IslandTheme.surfaceHover
        radius: IslandTheme.controlRadius

        Rectangle {
            visible: control.currentIndex >= 0 && control.currentIndex < buttons.count
            x: control.leftPadding + Math.max(0, control.currentIndex) * control.cellWidth
            y: control.topPadding
            width: control.cellWidth
            height: control.availableHeight
            radius: IslandTheme.controlRadius - 1
            color: control.selectionColor
            Behavior on x {
                enabled: control.visible && control.currentIndex >= 0
                NumberAnimation {
                    duration: IslandTheme.motion(control, IslandTheme.slideDuration)
                    easing.type: Easing.OutCubic
                }
            }
        }
    }

    contentItem: RowLayout {
        spacing: 0
        uniformCellSizes: true

        Repeater {
            id: buttons
            model: control.model
            delegate: Basic.Button {
                id: segment
                required property int index
                required property var modelData
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                implicitHeight: IslandTheme.segmentItemHeight
                implicitWidth: implicitContentWidth + 16
                padding: 0
                hoverEnabled: true
                focusPolicy: Qt.StrongFocus
                text: String(modelData)
                Accessible.role: Accessible.RadioButton
                Accessible.checked: index === control.currentIndex
                onClicked: control.activated(index)
                Keys.onRightPressed: focusSegment(index + 1)
                Keys.onLeftPressed: focusSegment(index - 1)
                function focusSegment(target) {
                    const other = buttons.itemAt((target + buttons.count) % buttons.count)
                    if (other)
                        other.forceActiveFocus(Qt.TabFocusReason)
                }

                contentItem: Text {
                    text: segment.text
                    textFormat: Text.PlainText
                    color: segment.index === control.currentIndex || segment.hovered
                        ? IslandTheme.primaryText : IslandTheme.secondaryText
                    font.family: IslandTheme.fontFamily
                    font.pixelSize: 11
                    font.weight: Font.DemiBold
                    horizontalAlignment: Text.AlignHCenter
                    verticalAlignment: Text.AlignVCenter
                    elide: Text.ElideRight
                }

                background: Rectangle {
                    radius: IslandTheme.controlRadius - 1
                    color: segment.down ? IslandTheme.surfaceRaised
                        : segment.hovered ? IslandTheme.surface : "transparent"
                    border.color: IslandTheme.focus
                    border.width: segment.visualFocus ? 1 : 0
                    Behavior on color {
                        ColorAnimation { duration: IslandTheme.motion(control, IslandTheme.hoverDuration) }
                    }
                }
            }
        }
    }
}
