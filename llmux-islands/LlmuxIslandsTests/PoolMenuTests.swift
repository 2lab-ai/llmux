import XCTest

/// `.prd/28` scenario 12: right-click a tile → Pool → a key; reopening the
/// menu shows the check mark on that key. The rows are a pure function of the
/// canonical state, so the check marks are verified here without a menu.
final class PoolMenuTests: XCTestCase {
    private let keys = [
        SharedKeyOption(id: "k-0000000a", name: "alpha"),
        SharedKeyOption(id: "k-0000000z", name: "Z"),
    ]

    func testGlobalSubscriptionChecksGlobalThenListsEveryKey() {
        let rows = PoolMenu.poolChoices(currentPool: "shared", currentLabel: "global", keys: keys)
        XCTAssertEqual(rows.map(\.title), ["Global", "alpha", "Z"])
        XCTAssertEqual(rows.map(\.pool), ["shared", "key:k-0000000a", "key:k-0000000z"])
        XCTAssertEqual(rows.map(\.checked), [true, false, false])
        XCTAssertTrue(rows.allSatisfy(\.enabled))
    }

    func testOlderDaemonWithoutPoolsReadsAsGlobal() {
        let rows = PoolMenu.poolChoices(currentPool: nil, currentLabel: nil, keys: keys)
        XCTAssertEqual(rows.first?.checked, true)
        XCTAssertNil(PoolMenu.tileLabel(pool: nil, label: nil, until: nil, now: Date()))
    }

    func testLentSubscriptionChecksItsKeyById() {
        // Two keys may share a name; the check follows the pool id.
        let twins = keys + [SharedKeyOption(id: "k-0000000y", name: "Z")]
        let rows = PoolMenu.poolChoices(currentPool: "key:k-0000000y", currentLabel: "Z", keys: twins)
        XCTAssertEqual(rows.filter(\.checked).map(\.pool), ["key:k-0000000y"])
        XCTAssertFalse(rows[0].checked)
    }

    func testNamedPoolIsShownCheckedAndDisabled() {
        let rows = PoolMenu.poolChoices(currentPool: "lent", currentLabel: "lent", keys: keys)
        XCTAssertEqual(rows.map(\.title), ["Global", "lent", "alpha", "Z"])
        XCTAssertEqual(rows[1], PoolMenuChoice(pool: "lent", title: "lent", checked: true, enabled: false))
        XCTAssertEqual(rows.filter(\.checked).count, 1)
    }

    func testUntilNextResetChecksTheKeyOnlyWhileTheLoanHasAnEndTime() {
        let open = PoolMenu.untilResetChoices(currentPool: "key:k-0000000z", hasEndTime: false, keys: keys)
        XCTAssertFalse(open.contains(where: \.checked))
        let timed = PoolMenu.untilResetChoices(currentPool: "key:k-0000000z", hasEndTime: true, keys: keys)
        XCTAssertEqual(timed.filter(\.checked).map(\.title), ["Z"])
        XCTAssertEqual(timed.map(\.pool), ["key:k-0000000a", "key:k-0000000z"])
    }

    func testTileLabelShowsTheKeyNameAndLocalEndTime() throws {
        let utc = try XCTUnwrap(TimeZone(identifier: "UTC"))
        let now = Date(timeIntervalSince1970: 1_797_000_000)
        let soon = now.addingTimeInterval(10 * 3_600)
        XCTAssertNil(PoolMenu.tileLabel(pool: "shared", label: "global", until: nil, now: now, timeZone: utc))
        XCTAssertEqual(PoolMenu.tileLabel(pool: "key:k-0000000z", label: "Z", until: nil, now: now, timeZone: utc), "Z")
        let expected = "Z · until " + Self.clock(soon, utc, "HH:mm")
        XCTAssertEqual(
            PoolMenu.tileLabel(pool: "key:k-0000000z", label: "Z", until: soon, now: now, timeZone: utc),
            expected
        )
        let later = now.addingTimeInterval(3 * 24 * 3_600)
        XCTAssertEqual(
            PoolMenu.tileLabel(pool: "lent", label: "lent", until: later, now: now, timeZone: utc),
            "lent · until " + Self.clock(later, utc, "M/d HH:mm")
        )
        XCTAssertEqual(PoolMenu.tileLabel(pool: "key:k-1", label: "  ", until: nil, now: now), "key:k-1")
    }

    private static func clock(_ date: Date, _ zone: TimeZone, _ format: String) -> String {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = zone
        formatter.dateFormat = format
        return formatter.string(from: date)
    }
}
