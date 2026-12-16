import QtQuick
import QtQuick.Controls.Basic as Basic
import org.kde.kirigami as Kirigami

Basic.Control {
    id: control

    property int type: Kirigami.MessageType.Information
    property string text: ""
    readonly property bool isError: type === Kirigami.MessageType.Error
    readonly property bool isWarning: type === Kirigami.MessageType.Warning
    readonly property color accentColor: isError ? IslandTheme.red
        : isWarning ? IslandTheme.amber : IslandTheme.secondaryText

    padding: 9
    contentItem: Text {
        text: control.text
        textFormat: Text.PlainText
        color: control.isError || control.isWarning ? control.accentColor : IslandTheme.secondaryText
        wrapMode: Text.Wrap
        font.family: IslandTheme.fontFamily
        font.pixelSize: 11
        font.weight: Font.Medium
    }

    background: Rectangle {
        radius: 8
        color: control.isError ? IslandTheme.redTint
            : control.isWarning ? IslandTheme.amberTint : IslandTheme.surface
        border.color: Qt.rgba(control.accentColor.r, control.accentColor.g, control.accentColor.b, 0.28)
        border.width: control.isError || control.isWarning ? 1 : 0
    }
}
