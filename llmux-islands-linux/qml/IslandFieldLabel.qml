import QtQuick
import QtQuick.Layouts

Text {
    Layout.alignment: Qt.AlignRight | Qt.AlignVCenter
    Layout.preferredWidth: IslandTheme.fieldLabelWidth
    Layout.preferredHeight: IslandTheme.controlHeight
    textFormat: Text.PlainText
    color: IslandTheme.secondaryText
    font.family: IslandTheme.fontFamily
    font.pixelSize: 11
    font.weight: Font.Medium
    horizontalAlignment: Text.AlignRight
    verticalAlignment: Text.AlignVCenter
    elide: Text.ElideRight
}
