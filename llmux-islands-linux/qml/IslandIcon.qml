import QtQuick

// Local 16 × 16 line symbols keep controls legible without a desktop icon theme.
Item {
    id: symbol
    property string name: ""
    property color color: IslandTheme.secondaryText
    property real size: 14
    property real weight: 1.45

    implicitWidth: size
    implicitHeight: size
    Accessible.ignored: true

    function outline(key) {
        const ring = "M8 1.5 A6.5 6.5 0 1 0 8 14.5 A6.5 6.5 0 1 0 8 1.5 Z "
        switch (key) {
        case "usage": return ring + "M3.9 8H4.5 M5.1 5.1L5.6 5.6 M8 3.8V4.6 M12.1 8H11.5 M7.2 9.5L11 5.1 M6.5 9.8A.8 .8 0 1 0 8.1 9.8A.8 .8 0 1 0 6.5 9.8Z"
        case "stats": return "M1 13.5H15 M2.3 11V6H3V11Z M6 11V2.5H6.7V11Z M9.7 11V4.5H10.4V11Z M13.4 11V7.5H14V11Z"
        case "screen": return "M2 2.5H14Q15 2.5 15 3.5V10.5Q15 11.5 14 11.5H2Q1 11.5 1 10.5V3.5Q1 2.5 2 2.5Z M8 11.5V14 M5.5 14H10.5"
        case "sound": return "M1.3 6H4L8 2.5V13.5L4 10H1.3Z M10.6 5.6Q12.6 8 10.6 10.4 M12.8 3.5Q16 8 12.8 12.5"
        case "eye": return "M1 8Q8 -1.2 15 8Q8 17.2 1 8Z M5.6 8A2.4 2.4 0 1 0 10.4 8A2.4 2.4 0 1 0 5.6 8Z"
        case "privacy": return "M2 1.8L14 14.2 M6 3.8Q11.1 2.8 15 8L13 10.2 M10.6 12Q5.3 13.9 1 8L3.2 5.6 M6.2 6.1Q4.7 11 9.9 9.9"
        case "calendar": return "M1.8 3.3H14.2V14H1.8Z M2 6.5H14 M5 2V4.2 M11 2V4.2 M5 9H5.2 M8 9H8.2 M11 9H11.2 M5 11.5H5.2 M8 11.5H8.2"
        case "key": return "M6.3 7.9A3.6 3.6 0 1 1 9.7 7.9V10H8.4V11.4H9.7V13.1L8 15L6.3 13.2Z M7.7 4.3H8.3"
        case "network":
        case "network-connect": return ring + "M1.5 8H14.5 M8 1.5C4.3 4.4 4.3 11.6 8 14.5 C11.7 11.6 11.7 4.4 8 1.5 M2.9 4.2Q8 6.2 13.1 4.2 M2.9 11.8Q8 9.8 13.1 11.8"
        case "update":
        case "system-software-update": return ring + "M8 4.7V11.2 M5.4 8.6L8 11.2L10.6 8.6"
        case "package": return "M8 1L14.4 4.5V11.5L8 15L1.6 11.5V4.5Z M1.6 4.5L8 8L14.4 4.5 M8 8V15 M5 2.7L11.5 6.1"
        case "events": return "M2 6H6L13.2 2.8V12L6 9H2Q1 9 1 7.5Q1 6 2 6Z M6 6V9 M3.7 9L5 13.5H7L6 9 M15 6.3V8.5"
        case "power": return "M8 1V7 M4.2 3.1A6.1 6.1 0 1 0 11.8 3.1"
        case "sliders": return "M1.5 4.5H7.5 M11.5 4.5H14.5 M1.5 11.5H4.5 M8.5 11.5H14.5 M7.5 4.5A2 2 0 1 0 11.5 4.5A2 2 0 1 0 7.5 4.5Z M4.5 11.5A2 2 0 1 0 8.5 11.5A2 2 0 1 0 4.5 11.5Z"
        case "info": return ring + "M7.4 7.4H8V11H9 M7.8 4.8H8.2"
        case "star": return "M8 1.1L10.2 5.5L15 6.2L11.5 9.6L12.4 14.4L8 12.1L3.6 14.4L4.5 9.6L1 6.2L5.8 5.5Z"
        case "quit":
        case "application-exit": return ring + "M5.8 5.8L10.2 10.2 M10.2 5.8L5.8 10.2"
        case "close":
        case "dialog-cancel": return "M3.8 3.8L12.2 12.2 M12.2 3.8L3.8 12.2"
        case "menu": return "M2 4H14 M2 8H14 M2 12H14"
        case "chevron-up": return "M2.9 10.3L8 5.3L13.1 10.3"
        case "chevron-down": return "M2.9 5.7L8 10.7L13.1 5.7"
        case "chevron-left": return "M10.2 2.9L5.2 8L10.2 13.1"
        case "chevron-right":
        case "go-next": return "M5.8 2.9L10.8 8L5.8 13.1"
        case "refresh":
        case "view-refresh": return "M12.4 4.2A5.8 5.8 0 1 0 13.7 9.4 M13 1.4V5H9.4"
        case "plus":
        case "list-add": return "M2.6 8H13.4 M8 2.6V13.4"
        case "minus": return "M2.6 8H13.4"
        case "check": return "M2.2 8.3L6.4 12.2L13.8 3.8"
        case "warning": return "M7.2 2Q8 .6 8.8 2L15 13Q15.3 14.2 14 14.2H2Q.7 14.2 1 13Z M8 6V9 M8 11.6V11.8"
        case "folder": return "M1.2 4Q1.2 2.7 2.5 2.7H6L7.8 4.5H13.5Q14.8 4.5 14.8 5.8V12Q14.8 13.3 13.5 13.3H2.5Q1.2 13.3 1.2 12Z M1.2 6.5H14.8"
        case "stack": return "M8 1L15 4.5L8 8L1 4.5Z M1 8L8 11.5L15 8 M1 11.5L8 15L15 11.5"
        case "ellipsis": return "M3 8H3.1 M8 8H8.1 M13 8H13.1"
        case "pause":
        case "media-playback-pause": return "M5.5 3.5V12.5 M10.5 3.5V12.5"
        case "play":
        case "media-playback-start": return "M4.5 2.8L13 8L4.5 13.2Z"
        case "copy":
        case "edit-copy": return "M5.5 5.5H14V14H5.5Z M2 10.5V2H10.5"
        case "notifications": return "M6.1 13.5Q8 16 9.9 13.5 M2 11.3L3.5 9V6.2A4.5 4.5 0 0 1 12.5 6.2V9L14 11.3Z M8 1V2"
        case "edit":
        case "document-edit": return "M2 10.8L11.4 1.4L14.6 4.6L5.2 14L1.4 14.6Z M9.6 3.2L12.8 6.4"
        case "trash":
        case "edit-delete": return "M2 4H14 M6 4V1.8H10V4 M3.5 4L4.2 14H11.8L12.5 4 M6.4 6.5V11.5 M9.6 6.5V11.5"
        case "external":
        case "internet-services": return "M7 3H2V14H13V9 M9.5 2H14V6.5 M14 2L6 10"
        default: return ""
        }
    }

    // Rendering the vector as an image also respects parent clipping with
    // Qt's software scene graph. Keep the texture at the display resolution.
    Image {
        anchors.centerIn: parent
        width: symbol.size
        height: symbol.size
        sourceSize: Qt.size(Math.ceil(width * Screen.devicePixelRatio),
                            Math.ceil(height * Screen.devicePixelRatio))
        opacity: symbol.color.a
        smooth: true
        antialiasing: true
        readonly property string path: symbol.outline(symbol.name)
        readonly property color ink: Qt.rgba(symbol.color.r, symbol.color.g, symbol.color.b, 1)
        source: path ? "data:image/svg+xml," + encodeURIComponent(
            '<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16">'
            + '<path stroke="' + ink + '" stroke-width="' + (symbol.name === "ellipsis" ? 2.9 : symbol.weight)
            + '" stroke-linecap="round" stroke-linejoin="round" fill="none" d="' + path + '"/></svg>') : ""
    }
}
