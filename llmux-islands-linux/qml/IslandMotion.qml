import QtQuick

// A single clock drives the top-anchored shape and its content. The current
// pose is the start of the next segment, even during a reversal. Only endpoint
// changes reach the native window or the Rust reducer.
QtObject {
    id: motion

    property bool reduced: false
    property real panelWidth: 232
    property real panelHeight: 38
    property real reveal: 0
    property real startWidth: 0
    property real startHeight: 0
    property real startReveal: 0
    property real endWidth: 0
    property real endHeight: 0
    property real endReveal: 0
    property real phase: 0
    readonly property bool moving: timeline.running
    signal settled()

    function matches(w, h, open) {
        return endWidth === w && endHeight === h && endReveal === (open ? 1 : 0)
    }

    function moveTo(w, h, open) {
        timeline.stop()
        startWidth = panelWidth
        startHeight = panelHeight
        startReveal = reveal
        endWidth = w
        endHeight = h
        endReveal = open ? 1 : 0
        if (reduced || (startReveal === 0 && !open)) {
            finish()
            return
        }
        var remaining = Math.abs(endReveal - startReveal)
        // Shorten an interrupted reveal according to the remaining distance.
        timeline.duration = remaining === 0 ? 130
            : Math.max(65, Math.round((open ? 225 : 175) * Math.sqrt(remaining)))
        timeline.start()
    }

    function finish() {
        panelWidth = endWidth
        panelHeight = endHeight
        reveal = endReveal
        settled()
    }

    onReducedChanged: {
        if (reduced && moving) {
            timeline.stop()
            finish()
        }
    }

    onPhaseChanged: {
        var remaining = 1 - phase
        var curve = remaining * remaining * remaining
        // The shoulders lead the opening. On close the surface tucks up
        // before contracting at its sides, without a rounded-rectangle jump.
        var lag = curve * phase * 1.65
        var opening = endReveal > startReveal
        panelWidth = endWidth + (startWidth - endWidth) * (opening ? curve : curve + lag)
        panelHeight = endHeight + (startHeight - endHeight) * (opening ? curve + lag * 0.4 : curve)
        reveal = endReveal + (startReveal - endReveal) * curve
    }

    property NumberAnimation timeline: NumberAnimation {
        target: motion
        property: "phase"
        from: 0
        to: 1
        onFinished: motion.finish()
    }
}
