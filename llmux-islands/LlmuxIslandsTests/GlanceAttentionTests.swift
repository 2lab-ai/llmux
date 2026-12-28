import XCTest

// NEEDS ATTENTION rules: worst first, "exhausted" = actual exhaustion only,
// window always named, stable tie-breaks, an action on every row.
final class GlanceAttentionTests: XCTestCase {
    private func record(
        _ name: String,
        status: String = "ok",
        sevenDay: Double? = nil,
        sevenResets: Int? = nil
    ) -> LlmuxAccountRecord {
        LlmuxAccountRecord(
            name: name,
            type: "oauth",
            group: "claude",
            status: status,
            sevenDay: sevenDay.map { LlmuxWindow(utilization: $0, resetsInSecs: sevenResets) },
            fableWeekly: nil,
            inFlight: 0,
            tokenExpiresAtMs: nil,
            paused: false
        )
    }

    private func resolve(_ records: [LlmuxAccountRecord]?) -> [GlanceAttention] {
        GlanceResolver.resolve(records: records)
    }

    // MARK: order

    func testHealthyIsCompletelyQuiet() {
        XCTAssertTrue(resolve([record("a", sevenDay: 0.10)]).isEmpty)
    }

    func testAPollWithoutAnAnswerHasNoRows() {
        XCTAssertTrue(resolve(nil).isEmpty)
    }

    func testAuthComesBeforeLimitBeforeLowQuotaBeforeDegraded() {
        let rows = resolve([
            record("slow", status: "degraded"),
            record("low", sevenDay: 0.93),
            record("gone", sevenDay: 1.0),
            record("broken", status: "auth_failed"),
        ])
        XCTAssertEqual(rows.map(\.account), ["broken", "gone", "low", "slow"])
        XCTAssertEqual(rows.map(\.kind), ["auth", "limit:7d", "low:7d", "degraded"])
    }

    // MARK: exhausted — actual exhaustion only

    func testEveryExhaustedAccountGetsOneRow() {
        let rows = resolve([
            record("one", sevenDay: 1.0),
            record("two", sevenDay: 1.0),
            record("fine", sevenDay: 0.2),
        ])
        XCTAssertEqual(rows.map(\.account), ["one", "two"])
        XCTAssertEqual(rows.map(\.reason), ["7d limit exhausted", "7d limit exhausted"])
    }

    func testNinetySevenPercentIsLowQuotaNotLimit() {
        // 97% used = 3% left: unusable soon, but NOT exhausted — the row must
        // say "7d 3% left" (estimating exhaustion is forbidden).
        let rows = resolve([record("hot", sevenDay: 0.97, sevenResets: 6120)])
        XCTAssertEqual(rows.map(\.reason), ["7d 3% left"])
        XCTAssertEqual(rows.first?.detail, "resets in 1h 42m")
    }

    // MARK: low quota — worst account first, window named

    func testLowQuotaListsTheWorstAccountFirst() {
        let rows = resolve([
            record("a", sevenDay: 0.91),
            record("b", sevenDay: 0.96),
        ])
        XCTAssertEqual(rows.map(\.account), ["b", "a"])
        XCTAssertEqual(rows.map(\.reason), ["7d 4% left", "7d 9% left"])
    }

    func testElevenPercentRemainingIsQuiet() {
        XCTAssertTrue(resolve([record("a", sevenDay: 0.89)]).isEmpty)
    }

    func testTieBreakFallsBackToAccountName() {
        // Same remaining on both: the account name decides, so the rows can
        // never swap places between polls.
        let rows = resolve([
            record("zed", sevenDay: 0.92),
            record("abe", sevenDay: 0.92),
        ])
        XCTAssertEqual(rows.map(\.account), ["abe", "zed"])
    }

    // MARK: 5h — no provider has a 5h window any more (2026-11-10)

    func testAnOlderDaemonsFiveHourWindowNeverReachesThePanel() throws {
        // An older daemon may still send `five_hour`; the record no longer
        // decodes it, so it is no candidate — the 7d window is the only quota
        // reading.
        let json = #"""
        [{"name": "gone5h", "type": "oauth", "status": "ok",
          "five_hour": {"utilization": 1.0, "resets_in_secs": 600},
          "seven_day": {"utilization": 0.10}},
         {"name": "seven", "type": "oauth", "status": "ok",
          "five_hour": {"utilization": 0.10},
          "seven_day": {"utilization": 0.95}}]
        """#
        let records = try JSONDecoder().decode([LlmuxAccountRecord].self, from: Data(json.utf8))
        let rows = resolve(records)
        XCTAssertEqual(rows.map(\.account), ["seven"])
        XCTAssertEqual(rows.map(\.reason), ["7d 5% left"])
    }

    // MARK: other statuses — unknown/cold never promoted

    func testUnknownStatusesAreNeverPromoted() {
        XCTAssertTrue(resolve([record("a", status: "cooldown"), record("b")]).isEmpty)
    }

    func testNonOperationalStatusesNeverPromoteTheirQuota() {
        // A cooldown/unknown/paused account may carry a real window, but its
        // quota is not something to act on.
        XCTAssertTrue(resolve([record("cooling", status: "cooldown", sevenDay: 1.0)]).isEmpty)
        XCTAssertTrue(resolve([record("weird", status: "mystery", sevenDay: 0.97)]).isEmpty)
        var paused = record("paused", sevenDay: 0.95)
        paused = LlmuxAccountRecord(
            name: paused.name, type: paused.type, group: paused.group,
            status: paused.status, sevenDay: paused.sevenDay,
            fableWeekly: nil, inFlight: 0, tokenExpiresAtMs: nil, paused: true
        )
        XCTAssertTrue(resolve([paused]).isEmpty)
    }

    func testAttentionRowsAlwaysCarryAnAction() {
        // An exhausted window with no reset time still says what to do.
        let noReset = resolve([record("gone", sevenDay: 1.0)])
        XCTAssertEqual(noReset.first?.detail, "reset unknown — rotate accounts")
        let degraded = resolve([record("a", status: "degraded")])
        XCTAssertEqual(degraded.first?.detail, "reported by daemon — check llmux logs")
    }

    func testTwoAccountsWithOneLabelEachKeepTheirRow() {
        // Masked names can be equal. The accounts are not, and an exhausted
        // one says nothing about the other.
        let rows = GlanceResolver.resolve(
            records: [record("masked", sevenDay: 0.95), record("masked", sevenDay: 1.0)],
            identity: { index, _ in "id\(index)" }
        )
        XCTAssertEqual(rows.map(\.kind), ["limit:7d", "low:7d"])
        XCTAssertEqual(rows.map(\.identity), ["id1", "id0"])
    }

    // MARK: display-name mapping (demo mode)

    func testDisplayNameMapsTheAccounts() {
        let rows = GlanceResolver.resolve(
            records: [record("real@secret.io", sevenDay: 0.93)],
            displayName: { index, _ in "user\(index)@example.com" }
        )
        XCTAssertEqual(rows.map(\.account), ["user0@example.com"])
    }

    // MARK: duration formatting

    func testDurationFormatting() {
        XCTAssertEqual(GlanceResolver.duration(50), "50s")
        XCTAssertEqual(GlanceResolver.duration(42 * 60), "42m")
        XCTAssertEqual(GlanceResolver.duration(6120), "1h 42m")
        XCTAssertEqual(GlanceResolver.duration(3 * 24 * 3600), "3d 0h")
    }
}
