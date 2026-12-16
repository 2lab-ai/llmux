import QtQuick
import QtTest
import "../../qml" as Shell

TestCase {
    name: "IslandMotion"
    when: windowShown

    Shell.IslandMotion { id: motion }
    SignalSpy { id: settled; target: motion; signalName: "settled" }

    function init() {
        motion.reduced = true
        motion.moveTo(232, 38, false)
        motion.reduced = false
        settled.clear()
    }

    function atRest(width, height, reveal) {
        tryCompare(motion, "moving", false)
        compare(motion.panelWidth, width)
        compare(motion.panelHeight, height)
        compare(motion.reveal, reveal)
        verify(motion.matches(width, height, reveal === 1))
    }

    function test_open_switch_close() {
        motion.moveTo(662, 640, true)
        atRest(662, 640, 1)
        motion.moveTo(542, 520, true)
        atRest(542, 520, 1)
        motion.moveTo(232, 38, false)
        atRest(232, 38, 0)
        compare(settled.count, 3)
    }

    function test_interrupt_both_directions() {
        // Sample a known pose instead of racing a frame deadline on CI.
        motion.moveTo(662, 640, true)
        for (const open of [false, true]) {
            motion.timeline.pause()
            motion.phase = 0.4
            const pose = [motion.panelWidth, motion.panelHeight, motion.reveal]
            verify(pose[0] > 232 && pose[0] < 662)
            verify(pose[1] > 38 && pose[1] < 640)
            verify(pose[2] > 0 && pose[2] < 1)
            motion.moveTo(open ? 662 : 232, open ? 640 : 38, open)
            compare([motion.panelWidth, motion.panelHeight, motion.reveal], pose)
        }
        atRest(662, 640, 1)
        compare(settled.count, 1)
    }

    function test_reduced_motion_finishes_immediately() {
        motion.moveTo(662, 640, true)
        verify(motion.moving)
        motion.reduced = true
        verify(!motion.moving)
        atRest(662, 640, 1)
        motion.moveTo(232, 38, false)
        verify(!motion.moving)
        atRest(232, 38, 0)
        compare(settled.count, 2)
    }
}
